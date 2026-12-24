use macudf_mmc::SECTOR_SIZE;

use crate::ecma167::{
    DescriptorTag, ExtentAd, LbAddr, LongAd, ShortAd, UDF_DESC_VERSION_3, UDF_REV_201,
    UdfTimestamp, alloc_type, decode_cs0, domain_suffix_udf201, encode_cs0, file_type,
    impl_id_suffix_macos, pad4, read_dstring, tag_id, udf_id_suffix_201, write_dstring,
    write_osta_charspec, write_regid,
};
use crate::error::{Result, UdfError};

pub const IMPL_IDENT: &[u8] = b"*macudf UDF 2.01";
pub const OSTA_DOMAIN_IDENT: &[u8] = b"*OSTA UDF Compliant";
pub const UDF_LV_INFO_IDENT: &[u8] = b"*UDF LV Info";
pub const UDF_VIRTUAL_PART_IDENT: &[u8] = b"*UDF Virtual Partition";
pub const VAT_HEADER_LEN_201: u16 = 152;
pub const NO_PREV_VAT: u32 = 0xFFFF_FFFF;
/// ECMA-167 / OSTA UDF 2.01 File Identifier length field (`L_FI`) is a `u8` (max 255 bytes CS0).
pub const MAX_FID_NAME_CS0_BYTES: usize = 255;

/// Validate a filename against UDF CS0 `L_FI` length bounds (<= 255 encoded bytes) and return its CS0 bytes.
pub fn validate_udf_filename(name: &str) -> Result<Vec<u8>> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err(UdfError::InvalidPath(name.to_string()));
    }
    let encoded = encode_cs0(name);
    if encoded.len() > MAX_FID_NAME_CS0_BYTES {
        return Err(UdfError::NameTooLong(name.to_string()));
    }
    Ok(encoded)
}

/// Parsed File Entry (Tag 261) or Extended File Entry (Tag 266).
#[derive(Debug, Clone)]
pub struct ParsedIcb {
    pub is_extended: bool,
    pub tag_location: u32,
    pub file_type: u8,
    pub icb_flags: u16,
    pub uid: u32,
    pub gid: u32,
    pub permissions: u32,
    pub file_link_count: u16,
    pub information_length: u64,
    pub logical_blocks_recorded: u64,
    pub access_time: UdfTimestamp,
    pub modify_time: UdfTimestamp,
    pub attr_time: UdfTimestamp,
    pub create_time: Option<UdfTimestamp>,
    pub unique_id: u64,
    pub alloc_descriptors: Vec<u8>,
}

impl ParsedIcb {
    pub fn alloc_strategy(&self) -> u16 {
        self.icb_flags & 0x0007
    }

    pub fn parse(sec: &[u8]) -> Result<Self> {
        let tag = DescriptorTag::parse(sec)
            .ok_or_else(|| UdfError::InvalidUdf("Invalid FE/EFE descriptor tag".into()))?;
        match tag.tag_id {
            tag_id::FILE_ENTRY => {
                if sec.len() < 176 {
                    return Err(UdfError::InvalidUdf("FE truncated".into()));
                }
                let ftype = sec[16 + 11];
                let icb_flags = u16::from_le_bytes([sec[16 + 18], sec[16 + 19]]);
                let uid = u32::from_le_bytes(sec[36..40].try_into().unwrap());
                let gid = u32::from_le_bytes(sec[40..44].try_into().unwrap());
                let permissions = u32::from_le_bytes(sec[44..48].try_into().unwrap());
                let file_link_count = u16::from_le_bytes(sec[48..50].try_into().unwrap());
                let information_length = u64::from_le_bytes(sec[56..64].try_into().unwrap());
                let logical_blocks_recorded = u64::from_le_bytes(sec[64..72].try_into().unwrap());
                let access_time = UdfTimestamp::parse(&sec[72..84]);
                let modify_time = UdfTimestamp::parse(&sec[84..96]);
                let attr_time = UdfTimestamp::parse(&sec[96..108]);
                let unique_id = u64::from_le_bytes(sec[160..168].try_into().unwrap());
                let l_ea = u32::from_le_bytes(sec[168..172].try_into().unwrap()) as usize;
                let l_ad = u32::from_le_bytes(sec[172..176].try_into().unwrap()) as usize;
                let ad_start = 176usize.checked_add(l_ea).ok_or_else(|| {
                    UdfError::InvalidUdf("FE l_ea overflow".into())
                })?;
                let ad_end = ad_start.checked_add(l_ad).ok_or_else(|| {
                    UdfError::InvalidUdf("FE l_ad overflow".into())
                })?;
                if ad_end > sec.len() {
                    return Err(UdfError::InvalidUdf("FE allocation descriptors out of bounds".into()));
                }
                Ok(Self {
                    is_extended: false,
                    tag_location: tag.tag_location,
                    file_type: ftype,
                    icb_flags,
                    uid,
                    gid,
                    permissions,
                    file_link_count,
                    information_length,
                    logical_blocks_recorded,
                    access_time,
                    modify_time,
                    attr_time,
                    create_time: None,
                    unique_id,
                    alloc_descriptors: sec[ad_start..ad_end].to_vec(),
                })
            }
            tag_id::EXTENDED_FILE_ENTRY => {
                if sec.len() < 216 {
                    return Err(UdfError::InvalidUdf("EFE truncated".into()));
                }
                let ftype = sec[16 + 11];
                let icb_flags = u16::from_le_bytes([sec[16 + 18], sec[16 + 19]]);
                let uid = u32::from_le_bytes(sec[36..40].try_into().unwrap());
                let gid = u32::from_le_bytes(sec[40..44].try_into().unwrap());
                let permissions = u32::from_le_bytes(sec[44..48].try_into().unwrap());
                let file_link_count = u16::from_le_bytes(sec[48..50].try_into().unwrap());
                let information_length = u64::from_le_bytes(sec[56..64].try_into().unwrap());
                // ObjectSize is at 64..72 in EFE
                let logical_blocks_recorded = u64::from_le_bytes(sec[72..80].try_into().unwrap());
                let access_time = UdfTimestamp::parse(&sec[80..92]);
                let modify_time = UdfTimestamp::parse(&sec[92..104]);
                let create_time = Some(UdfTimestamp::parse(&sec[104..116]));
                let attr_time = UdfTimestamp::parse(&sec[116..128]);
                let unique_id = u64::from_le_bytes(sec[200..208].try_into().unwrap());
                let l_ea = u32::from_le_bytes(sec[208..212].try_into().unwrap()) as usize;
                let l_ad = u32::from_le_bytes(sec[212..216].try_into().unwrap()) as usize;
                let ad_start = 216usize.checked_add(l_ea).ok_or_else(|| {
                    UdfError::InvalidUdf("EFE l_ea overflow".into())
                })?;
                let ad_end = ad_start.checked_add(l_ad).ok_or_else(|| {
                    UdfError::InvalidUdf("EFE l_ad overflow".into())
                })?;
                if ad_end > sec.len() {
                    return Err(UdfError::InvalidUdf("EFE allocation descriptors out of bounds".into()));
                }
                Ok(Self {
                    is_extended: true,
                    tag_location: tag.tag_location,
                    file_type: ftype,
                    icb_flags,
                    uid,
                    gid,
                    permissions,
                    file_link_count,
                    information_length,
                    logical_blocks_recorded,
                    access_time,
                    modify_time,
                    attr_time,
                    create_time,
                    unique_id,
                    alloc_descriptors: sec[ad_start..ad_end].to_vec(),
                })
            }
            other => Err(UdfError::InvalidUdf(format!(
                "Expected FE (261) or EFE (266), found tag {other}"
            ))),
        }
    }
}

/// Parsed File Identifier Descriptor (Tag 257).
#[derive(Debug, Clone)]
pub struct ParsedFid {
    pub file_version_number: u16,
    pub file_characteristics: u8,
    pub icb: LongAd,
    pub name: String,
    pub raw_name_cs0: Vec<u8>,
}

impl ParsedFid {
    pub fn is_deleted(&self) -> bool {
        (self.file_characteristics & crate::ecma167::fid_char::DELETED) != 0
    }

    pub fn is_directory(&self) -> bool {
        (self.file_characteristics & crate::ecma167::fid_char::DIRECTORY) != 0
    }

    pub fn is_parent(&self) -> bool {
        (self.file_characteristics & crate::ecma167::fid_char::PARENT) != 0
    }

    pub fn encoded_len(&self) -> usize {
        pad4(38 + self.raw_name_cs0.len())
    }

    /// Parse all FIDs from a contiguous directory byte stream.
    pub fn parse_stream(data: &[u8]) -> Result<Vec<Self>> {
        let mut out = Vec::new();
        let mut off = 0usize;
        while off < data.len() {
            if off + 38 > data.len() {
                return Err(UdfError::InvalidUdf("Truncated FID in directory stream".into()));
            }
            let tag = DescriptorTag::parse(&data[off..]).ok_or_else(|| {
                UdfError::InvalidUdf(format!("Invalid FID descriptor tag at dir offset {off}"))
            })?;
            if tag.tag_id != tag_id::FILE_IDENT_DESC {
                return Err(UdfError::InvalidUdf(format!(
                    "Expected FID tag 257 at dir offset {off}, got {}",
                    tag.tag_id
                )));
            }
            let file_version_number = u16::from_le_bytes([data[off + 16], data[off + 17]]);
            let file_characteristics = data[off + 18];
            let l_fi = data[off + 19] as usize;
            let icb = LongAd::parse(&data[off + 20..off + 36]);
            let l_iu = u16::from_le_bytes([data[off + 36], data[off + 37]]) as usize;

            let name_start = off + 38 + l_iu;
            let name_end = name_start + l_fi;
            let total_len = pad4(38 + l_iu + l_fi);
            if off + total_len > data.len() {
                return Err(UdfError::InvalidUdf("FID extends past end of directory stream".into()));
            }
            let raw_name = data[name_start..name_end].to_vec();
            let name = decode_cs0(&raw_name)?;
            out.push(Self {
                file_version_number,
                file_characteristics,
                icb,
                name,
                raw_name_cs0: raw_name,
            });
            off += total_len;
        }
        Ok(out)
    }

    /// Encode this FID at `tag_location` (block containing start of this FID).
    pub fn encode(&self, tag_serial: u16, tag_location: u32) -> Result<Vec<u8>> {
        let l_fi = self.raw_name_cs0.len();
        if l_fi > MAX_FID_NAME_CS0_BYTES {
            return Err(UdfError::NameTooLong(self.name.clone()));
        }
        let total = pad4(38 + l_fi);
        let mut buf = vec![0u8; total];
        buf[16..18].copy_from_slice(&self.file_version_number.to_le_bytes());
        buf[18] = self.file_characteristics;
        buf[19] = l_fi as u8;
        self.icb.write(&mut buf[20..36]);
        buf[36..38].copy_from_slice(&0u16.to_le_bytes()); // L_IU = 0
        buf[38..38 + l_fi].copy_from_slice(&self.raw_name_cs0);
        DescriptorTag::stamp(
            &mut buf,
            tag_id::FILE_IDENT_DESC,
            UDF_DESC_VERSION_3,
            tag_serial,
            (total - 16) as u16,
            tag_location,
        );
        Ok(buf)
    }

    pub fn new_parent(parent_icb: LongAd) -> Self {
        Self {
            file_version_number: 1,
            file_characteristics: crate::ecma167::fid_char::DIRECTORY
                | crate::ecma167::fid_char::PARENT,
            icb: parent_icb,
            name: String::new(),
            raw_name_cs0: Vec::new(),
        }
    }

    pub fn try_new_entry(name: &str, is_dir: bool, icb: LongAd) -> Result<Self> {
        let raw_name_cs0 = validate_udf_filename(name)?;
        Ok(Self {
            file_version_number: 1,
            file_characteristics: if is_dir {
                crate::ecma167::fid_char::DIRECTORY
            } else {
                0
            },
            icb,
            name: name.to_string(),
            raw_name_cs0,
        })
    }
}

/// Serialize a list of FIDs, stamping each FID's `TagLocation` properly:
/// - If `base_block_inline` is `Some(v_lbn)`: directory is stored inline inside EFE at virtual LBN `v_lbn`,
///   so every FID has `tag_location = v_lbn`.
/// - If `base_block_inline` is `None`: directory is stored in external physical blocks starting at `ext_start_lbn`,
///   so each FID at byte offset `off` gets `tag_location = ext_start_lbn + (off / SECTOR_SIZE)`.
pub fn encode_fid_stream(
    fids: &[ParsedFid],
    tag_serial: u16,
    base_block_inline: Option<u32>,
    ext_start_lbn: u32,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for fid in fids {
        let loc = match base_block_inline {
            Some(v) => v,
            None => ext_start_lbn + (out.len() / SECTOR_SIZE) as u32,
        };
        out.extend_from_slice(&fid.encode(tag_serial, loc)?);
    }
    Ok(out)
}

/// Parsed UDF 2.01 VAT payload (header + mapping entries).
#[derive(Debug, Clone)]
pub struct ParsedVat {
    pub is_udf201: bool,
    pub volume_label: String,
    pub prev_vat_lbn: u32,
    pub num_files: u32,
    pub num_dirs: u32,
    pub min_read_rev: u16,
    pub min_write_rev: u16,
    pub max_write_rev: u16,
    pub entries: Vec<u32>,
}

impl ParsedVat {
    pub fn parse_udf201(data: &[u8]) -> Result<Self> {
        if data.len() < VAT_HEADER_LEN_201 as usize {
            return Err(UdfError::InvalidUdf(format!(
                "UDF 2.01 VAT payload too short ({} < {})",
                data.len(),
                VAT_HEADER_LEN_201
            )));
        }
        let header_len = u16::from_le_bytes([data[0], data[1]]) as usize;
        let impl_use_len = u16::from_le_bytes([data[2], data[3]]) as usize;
        if header_len < VAT_HEADER_LEN_201 as usize || header_len > data.len() {
            return Err(UdfError::InvalidUdf(format!(
                "Invalid VAT header length {header_len} (payload len {})",
                data.len()
            )));
        }
        let volume_label = read_dstring(&data[4..132])?;
        let prev_vat_lbn = u32::from_le_bytes(data[132..136].try_into().unwrap());
        let num_files = u32::from_le_bytes(data[136..140].try_into().unwrap());
        let num_dirs = u32::from_le_bytes(data[140..144].try_into().unwrap());
        let min_read_rev = u16::from_le_bytes(data[144..146].try_into().unwrap());
        let min_write_rev = u16::from_le_bytes(data[146..148].try_into().unwrap());
        let max_write_rev = u16::from_le_bytes(data[148..150].try_into().unwrap());
        let _ = impl_use_len;

        let table_bytes = &data[header_len..];
        let count = table_bytes.len() / 4;
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let off = i * 4;
            entries.push(u32::from_le_bytes(
                table_bytes[off..off + 4].try_into().unwrap(),
            ));
        }

        Ok(Self {
            is_udf201: true,
            volume_label,
            prev_vat_lbn,
            num_files,
            num_dirs,
            min_read_rev,
            min_write_rev,
            max_write_rev,
            entries,
        })
    }

    /// Parse legacy UDF 1.50 VAT (table comes first, 36-byte trailer at end).
    pub fn parse_udf150(data: &[u8]) -> Result<Self> {
        if data.len() < 36 {
            return Err(UdfError::InvalidUdf("UDF 1.50 VAT shorter than 36 bytes".into()));
        }
        let tail = &data[data.len() - 36..];
        if !tail[1..24].starts_with(b"*UDF Virtual Alloc Tbl") {
            return Err(UdfError::InvalidUdf("Missing UDF 1.50 VAT regid trailer".into()));
        }
        let prev_vat_lbn = u32::from_le_bytes(tail[32..36].try_into().unwrap());
        let table_bytes = &data[..data.len() - 36];
        let count = table_bytes.len() / 4;
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let off = i * 4;
            entries.push(u32::from_le_bytes(
                table_bytes[off..off + 4].try_into().unwrap(),
            ));
        }
        Ok(Self {
            is_udf201: false,
            volume_label: String::new(),
            prev_vat_lbn,
            num_files: 0,
            num_dirs: 1,
            min_read_rev: 0x0150,
            min_write_rev: 0x0150,
            max_write_rev: 0x0150,
            entries,
        })
    }

    pub fn encode_udf201(&self) -> Vec<u8> {
        let mut out = vec![0u8; VAT_HEADER_LEN_201 as usize + self.entries.len() * 4];
        out[0..2].copy_from_slice(&VAT_HEADER_LEN_201.to_le_bytes());
        out[2..4].copy_from_slice(&0u16.to_le_bytes()); // Length of Impl Use = 0
        write_dstring(&mut out[4..132], &self.volume_label);
        out[132..136].copy_from_slice(&self.prev_vat_lbn.to_le_bytes());
        out[136..140].copy_from_slice(&self.num_files.to_le_bytes());
        out[140..144].copy_from_slice(&self.num_dirs.to_le_bytes());
        out[144..146].copy_from_slice(&self.min_read_rev.to_le_bytes());
        out[146..148].copy_from_slice(&self.min_write_rev.to_le_bytes());
        out[148..150].copy_from_slice(&self.max_write_rev.to_le_bytes());
        out[150..152].copy_from_slice(&0u16.to_le_bytes());
        for (idx, &p_lbn) in self.entries.iter().enumerate() {
            let off = VAT_HEADER_LEN_201 as usize + idx * 4;
            out[off..off + 4].copy_from_slice(&p_lbn.to_le_bytes());
        }
        out
    }
}

/// Build an Extended File Entry (Tag 266) sector for a file or directory.
#[allow(clippy::too_many_arguments)]
pub fn build_efe_sector(
    tag_serial: u16,
    tag_location: u32,
    ftype: u8,
    alloc_strat: u16,
    permissions: u32,
    file_link_count: u16,
    info_length: u64,
    logical_blocks_recorded: u64,
    ts: UdfTimestamp,
    unique_id: u64,
    alloc_descriptors: &[u8],
) -> [u8; SECTOR_SIZE] {
    assert!(216 + alloc_descriptors.len() <= SECTOR_SIZE);
    let mut sec = [0u8; SECTOR_SIZE];

    // ICB Tag at offset 16..36 (20 bytes)
    // PriorRecordedNumberOfDirectEntries = 0 (16..20)
    // StrategyType = 4 (20..22)
    sec[20..22].copy_from_slice(&4u16.to_le_bytes());
    // StrategyParameter = 0 (22..24)
    // MaximumNumberOfEntries = 1 (24..26)
    sec[24..26].copy_from_slice(&1u16.to_le_bytes());
    // Reserved = 0 (26)
    sec[27] = ftype;
    // ParentICBLocation = 0 (28..34)
    // Flags (34..36): alloc_strat | 0x0020 (archive)
    let flags = (alloc_strat & 0x0007) | 0x0020;
    sec[34..36].copy_from_slice(&flags.to_le_bytes());

    // UID / GID = 0xFFFFFFFF (standard UDF "unspecified/everyone" for cross-platform compatibility)
    sec[36..40].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    sec[40..44].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    sec[44..48].copy_from_slice(&permissions.to_le_bytes());
    sec[48..50].copy_from_slice(&file_link_count.to_le_bytes());
    // RecordFormat (50) = 0, RecordDisplayAttr (51) = 0, RecordLength (52..56) = 0
    sec[56..64].copy_from_slice(&info_length.to_le_bytes());
    // ObjectSize (64..72) = info_length
    sec[64..72].copy_from_slice(&info_length.to_le_bytes());
    sec[72..80].copy_from_slice(&logical_blocks_recorded.to_le_bytes());
    ts.write(&mut sec[80..92]); // AccessTime
    ts.write(&mut sec[92..104]); // ModificationTime
    ts.write(&mut sec[104..116]); // CreationTime
    ts.write(&mut sec[116..128]); // AttributeTime
    // Checkpoint = 1 (128..132)
    sec[128..132].copy_from_slice(&1u32.to_le_bytes());
    // Reserved (132..136) = 0, ExtendedAttributeICB (136..152) = 0, StreamDirectoryICB (152..168) = 0
    write_regid(&mut sec[168..200], 0, IMPL_IDENT, &impl_id_suffix_macos());
    sec[200..208].copy_from_slice(&unique_id.to_le_bytes());
    sec[208..212].copy_from_slice(&0u32.to_le_bytes()); // L_EA = 0
    sec[212..216].copy_from_slice(&(alloc_descriptors.len() as u32).to_le_bytes());
    sec[216..216 + alloc_descriptors.len()].copy_from_slice(alloc_descriptors);

    let crc_len = (216 + alloc_descriptors.len() - 16) as u16;
    DescriptorTag::stamp(
        &mut sec,
        tag_id::EXTENDED_FILE_ENTRY,
        UDF_DESC_VERSION_3,
        tag_serial,
        crc_len,
        tag_location,
    );
    sec
}

/// Compute the exact number of sectors `build_vat_sectors` will emit for `vat`.
pub fn vat_sector_count(vat: &ParsedVat) -> usize {
    let payload_len = VAT_HEADER_LEN_201 as usize + vat.entries.len() * 4;
    let max_inline = SECTOR_SIZE - 176;
    if payload_len <= max_inline {
        1
    } else {
        payload_len.div_ceil(SECTOR_SIZE) + 1
    }
}

/// Build the VAT ICB File Entry (Tag 261, file_type = 248) plus any preceding data sectors
/// if the VAT exceeds inline capacity (`1872` bytes = 430 virtual entries).
///
/// `start_phys_lbn` is the Physical Partition–relative LBN where the first output sector will be written.
/// The LAST sector returned is ALWAYS the VAT ICB itself!
pub fn build_vat_sectors(
    vat: &ParsedVat,
    start_phys_lbn: u32,
    tag_serial: u16,
    ts: UdfTimestamp,
) -> (Vec<[u8; SECTOR_SIZE]>, u32) {
    let payload = vat.encode_udf201();
    let max_inline = SECTOR_SIZE - 176;
    let expected_sectors = vat_sector_count(vat);

    if payload.len() <= max_inline {
        let mut fe = [0u8; SECTOR_SIZE];
        fe[20..22].copy_from_slice(&4u16.to_le_bytes()); // Strategy 4
        fe[24..26].copy_from_slice(&1u16.to_le_bytes()); // MaxEntries 1
        fe[27] = file_type::VAT;
        fe[34..36].copy_from_slice(&alloc_type::INLINE.to_le_bytes());
        fe[36..40].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        fe[40..44].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        fe[44..48].copy_from_slice(&0x0000_14A5u32.to_le_bytes()); // r-xr-xr-x / rwxrwxrwx
        fe[48..50].copy_from_slice(&1u16.to_le_bytes());
        fe[56..64].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        fe[64..72].copy_from_slice(&0u64.to_le_bytes()); // inline => 0 logical blocks recorded
        ts.write(&mut fe[72..84]);
        ts.write(&mut fe[84..96]);
        ts.write(&mut fe[96..108]);
        fe[108..112].copy_from_slice(&1u32.to_le_bytes()); // Checkpoint = 1
        write_regid(&mut fe[128..160], 0, IMPL_IDENT, &impl_id_suffix_macos());
        fe[160..168].copy_from_slice(&0u64.to_le_bytes()); // UniqueID = 0
        fe[168..172].copy_from_slice(&0u32.to_le_bytes()); // L_EA = 0
        fe[172..176].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        fe[176..176 + payload.len()].copy_from_slice(&payload);

        let crc_len = (176 + payload.len() - 16) as u16;
        DescriptorTag::stamp(
            &mut fe,
            tag_id::FILE_ENTRY,
            UDF_DESC_VERSION_3,
            tag_serial,
            crc_len,
            start_phys_lbn,
        );
        debug_assert_eq!(1, expected_sectors);
        (vec![fe], start_phys_lbn)
    } else {
        // Store VAT data in contiguous physical sectors starting at `start_phys_lbn`,
        // followed immediately by the VAT ICB FE sector referencing them via Short ADs.
        let data_sectors = payload.len().div_ceil(SECTOR_SIZE);
        let mut out = Vec::with_capacity(data_sectors + 1);
        for i in 0..data_sectors {
            let mut sec = [0u8; SECTOR_SIZE];
            let s = i * SECTOR_SIZE;
            let e = (s + SECTOR_SIZE).min(payload.len());
            sec[..e - s].copy_from_slice(&payload[s..e]);
            out.push(sec);
        }

        let vat_icb_lbn = start_phys_lbn + data_sectors as u32;
        let short_ad = ShortAd::new_recorded(payload.len() as u32, start_phys_lbn);
        let mut ad_bytes = [0u8; 8];
        short_ad.write(&mut ad_bytes);

        let mut fe = [0u8; SECTOR_SIZE];
        fe[20..22].copy_from_slice(&4u16.to_le_bytes());
        fe[24..26].copy_from_slice(&1u16.to_le_bytes());
        fe[27] = file_type::VAT;
        fe[34..36].copy_from_slice(&alloc_type::SHORT_AD.to_le_bytes());
        fe[36..40].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        fe[40..44].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        fe[44..48].copy_from_slice(&0x0000_14A5u32.to_le_bytes());
        fe[48..50].copy_from_slice(&1u16.to_le_bytes());
        fe[56..64].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        fe[64..72].copy_from_slice(&(data_sectors as u64).to_le_bytes());
        ts.write(&mut fe[72..84]);
        ts.write(&mut fe[84..96]);
        ts.write(&mut fe[96..108]);
        fe[108..112].copy_from_slice(&1u32.to_le_bytes());
        write_regid(&mut fe[128..160], 0, IMPL_IDENT, &impl_id_suffix_macos());
        fe[160..168].copy_from_slice(&0u64.to_le_bytes());
        fe[168..172].copy_from_slice(&0u32.to_le_bytes());
        fe[172..176].copy_from_slice(&(ad_bytes.len() as u32).to_le_bytes());
        fe[176..184].copy_from_slice(&ad_bytes);

        let crc_len = (176 + ad_bytes.len() - 16) as u16;
        DescriptorTag::stamp(
            &mut fe,
            tag_id::FILE_ENTRY,
            UDF_DESC_VERSION_3,
            tag_serial,
            crc_len,
            vat_icb_lbn,
        );
        out.push(fe);
        debug_assert_eq!(out.len(), expected_sectors);
        (out, vat_icb_lbn)
    }
}

/// Build VRS sector (`BEA01`, `NSR03`, or `TEA01`).
pub fn build_vrs_sector(std_ident: &[u8; 5]) -> [u8; SECTOR_SIZE] {
    let mut sec = [0u8; SECTOR_SIZE];
    sec[0] = 0; // Structure Type
    sec[1..6].copy_from_slice(std_ident);
    sec[6] = 1; // Structure Version
    sec
}

pub fn build_pvd_sector(
    tag_loc: u32,
    tag_serial: u16,
    volume_label: &str,
    vol_set_id: &str,
    ts: UdfTimestamp,
) -> [u8; SECTOR_SIZE] {
    let mut sec = [0u8; SECTOR_SIZE];
    sec[16..20].copy_from_slice(&0u32.to_le_bytes()); // VDS Number = 0
    sec[20..24].copy_from_slice(&0u32.to_le_bytes()); // Primary Vol Desc Number = 0
    write_dstring(&mut sec[24..56], volume_label); // VolumeIdentifier[32]
    sec[56..58].copy_from_slice(&1u16.to_le_bytes()); // VolumeSequenceNumber = 1
    sec[58..60].copy_from_slice(&1u16.to_le_bytes()); // MaxVolumeSequenceNumber = 1
    sec[60..62].copy_from_slice(&2u16.to_le_bytes()); // InterchangeLevel = 2
    sec[62..64].copy_from_slice(&2u16.to_le_bytes()); // MaxInterchangeLevel = 2
    sec[64..68].copy_from_slice(&1u32.to_le_bytes()); // CharacterSetList = 1 (CS0)
    sec[68..72].copy_from_slice(&1u32.to_le_bytes()); // MaxCharacterSetList = 1
    write_dstring(&mut sec[72..200], vol_set_id); // VolumeSetIdentifier[128]
    write_osta_charspec(&mut sec[200..264]); // DescriptorCharacterSet
    write_osta_charspec(&mut sec[264..328]); // ExplanatoryCharacterSet
    // VolumeAbstract (328..336) & VolumeCopyrightNotice (336..344) = 0
    // ApplicationIdentifier (344..376) = 0
    ts.write(&mut sec[376..388]); // RecordingDateAndTime
    write_regid(&mut sec[388..420], 0, IMPL_IDENT, &impl_id_suffix_macos());
    // ImplementationUse (420..484) = 0
    // PredecessorVolumeDescriptorSequenceLocation (484..488) = 0
    // Flags (488..490) = 0x0001 (Common Volume Set)
    sec[488..490].copy_from_slice(&1u16.to_le_bytes());

    DescriptorTag::stamp(
        &mut sec,
        tag_id::PRIMARY_VOLUME_DESC,
        UDF_DESC_VERSION_3,
        tag_serial,
        512 - 16,
        tag_loc,
    );
    sec
}

pub fn build_iuvd_sector(
    tag_loc: u32,
    tag_serial: u16,
    volume_label: &str,
) -> [u8; SECTOR_SIZE] {
    let mut sec = [0u8; SECTOR_SIZE];
    sec[16..20].copy_from_slice(&1u32.to_le_bytes()); // VDS Number = 1
    write_regid(&mut sec[20..52], 0, UDF_LV_INFO_IDENT, &udf_id_suffix_201());
    // LVInformation (460 bytes at offset 52..512)
    write_osta_charspec(&mut sec[52..116]); // LVICharset
    write_dstring(&mut sec[116..244], volume_label); // LogicalVolumeIdentifier[128]
    // LVInfo1 (244..280), LVInfo2 (280..316), LVInfo3 (316..352)
    write_regid(&mut sec[352..384], 0, IMPL_IDENT, &impl_id_suffix_macos());

    DescriptorTag::stamp(
        &mut sec,
        tag_id::IMPL_USE_VOLUME_DESC,
        UDF_DESC_VERSION_3,
        tag_serial,
        512 - 16,
        tag_loc,
    );
    sec
}

pub fn build_pd_sector(
    tag_loc: u32,
    tag_serial: u16,
    partition_start: u32,
    partition_length: u32,
) -> [u8; SECTOR_SIZE] {
    let mut sec = [0u8; SECTOR_SIZE];
    sec[16..20].copy_from_slice(&2u32.to_le_bytes()); // VDS Number = 2
    sec[20..22].copy_from_slice(&1u16.to_le_bytes()); // PartitionFlags: bit 0 = Volume Space Allocated
    sec[22..24].copy_from_slice(&0u16.to_le_bytes()); // PartitionNumber = 0
    write_regid(&mut sec[24..56], 0x02, b"+NSR03", &[0; 8]); // PartitionContents
    // PartitionContentsUse (56..184) = 0 (No Partition Header Descriptor for Write-Once VAT)
    sec[184..188].copy_from_slice(&2u32.to_le_bytes()); // AccessType = 2 (Write-Once!)
    sec[188..192].copy_from_slice(&partition_start.to_le_bytes());
    sec[192..196].copy_from_slice(&partition_length.to_le_bytes());
    write_regid(&mut sec[196..228], 0, IMPL_IDENT, &impl_id_suffix_macos());

    DescriptorTag::stamp(
        &mut sec,
        tag_id::PARTITION_DESC,
        UDF_DESC_VERSION_3,
        tag_serial,
        512 - 16,
        tag_loc,
    );
    sec
}

pub fn build_lvd_sector(
    tag_loc: u32,
    tag_serial: u16,
    volume_label: &str,
    lvis_loc: u32,
    lvis_len: u32,
) -> [u8; SECTOR_SIZE] {
    let mut sec = [0u8; SECTOR_SIZE];
    sec[16..20].copy_from_slice(&3u32.to_le_bytes()); // VDS Number = 3
    write_osta_charspec(&mut sec[20..84]); // DescriptorCharacterSet
    write_dstring(&mut sec[84..212], volume_label); // LogicalVolumeIdentifier[128]
    sec[212..216].copy_from_slice(&(SECTOR_SIZE as u32).to_le_bytes()); // LogicalBlockSize = 2048
    write_regid(&mut sec[216..248], 0, OSTA_DOMAIN_IDENT, &domain_suffix_udf201());

    // LogicalVolumeContentsUse = long_ad pointing to FSD at Virtual Partition 1, LBN 0
    let fsd_ad = LongAd::new_recorded(SECTOR_SIZE as u32, 0, 1);
    fsd_ad.write(&mut sec[248..264]);

    let map_table_len: u32 = 6 + 64; // Map 0 (Type 1, 6B) + Map 1 (Type 2 Virtual, 64B)
    sec[264..268].copy_from_slice(&map_table_len.to_le_bytes());
    sec[268..272].copy_from_slice(&2u32.to_le_bytes()); // NumberOfPartitionMaps = 2
    write_regid(&mut sec[272..304], 0, IMPL_IDENT, &impl_id_suffix_macos());
    // ImplementationUse (304..432) = 0
    ExtentAd {
        length: lvis_len,
        location: lvis_loc,
    }
    .write(&mut sec[432..440]);

    // Partition Map 0: Type 1 (Physical Partition, 6 bytes at 440..446)
    sec[440] = 1; // Type 1
    sec[441] = 6; // Length 6
    sec[442..444].copy_from_slice(&1u16.to_le_bytes()); // VolumeSequenceNumber = 1
    sec[444..446].copy_from_slice(&0u16.to_le_bytes()); // PartitionNumber = 0

    // Partition Map 1: Type 2 (Virtual Partition, 64 bytes at 446..510)
    sec[446] = 2; // Type 2
    sec[447] = 64; // Length 64
    // Reserved (448..450) = 0
    write_regid(
        &mut sec[450..482],
        0,
        UDF_VIRTUAL_PART_IDENT,
        &udf_id_suffix_201(),
    );
    sec[482..484].copy_from_slice(&1u16.to_le_bytes()); // VolumeSequenceNumber = 1
    sec[484..486].copy_from_slice(&0u16.to_le_bytes()); // PartitionNumber = 0
    // Reserved (486..510) = 0

    let crc_len = (440 + map_table_len as usize - 16) as u16;
    DescriptorTag::stamp(
        &mut sec,
        tag_id::LOGICAL_VOLUME_DESC,
        UDF_DESC_VERSION_3,
        tag_serial,
        crc_len,
        tag_loc,
    );
    sec
}

pub fn build_usd_sector(tag_loc: u32, tag_serial: u16) -> [u8; SECTOR_SIZE] {
    let mut sec = [0u8; SECTOR_SIZE];
    sec[16..20].copy_from_slice(&4u32.to_le_bytes()); // VDS Number = 4
    sec[20..24].copy_from_slice(&0u32.to_le_bytes()); // NumberOfAllocationDescriptors = 0
    DescriptorTag::stamp(
        &mut sec,
        tag_id::UNALLOCATED_SPACE_DESC,
        UDF_DESC_VERSION_3,
        tag_serial,
        24 - 16,
        tag_loc,
    );
    sec
}

pub fn build_td_sector(tag_loc: u32, tag_serial: u16) -> [u8; SECTOR_SIZE] {
    let mut sec = [0u8; SECTOR_SIZE];
    DescriptorTag::stamp(
        &mut sec,
        tag_id::TERMINATING_DESC,
        UDF_DESC_VERSION_3,
        tag_serial,
        512 - 16,
        tag_loc,
    );
    sec
}

pub fn build_lvid_sector(
    tag_loc: u32,
    tag_serial: u16,
    partition_length: u32,
    ts: UdfTimestamp,
) -> [u8; SECTOR_SIZE] {
    let mut sec = [0u8; SECTOR_SIZE];
    ts.write(&mut sec[16..28]); // RecordingDateAndTime
    sec[28..32].copy_from_slice(&0u32.to_le_bytes()); // IntegrityType = 0 (OPEN for VAT!)
    // NextIntegrityExtent (32..40) = 0
    // LogicalVolumeContentsUse (40..72): UniqueID at offset 40..48
    sec[40..48].copy_from_slice(&16u64.to_le_bytes());
    let num_parts: u32 = 2;
    let l_iu: u32 = 46;
    sec[72..76].copy_from_slice(&num_parts.to_le_bytes());
    sec[76..80].copy_from_slice(&l_iu.to_le_bytes());

    // FreeSpaceTable[2] at 80..88: 0xFFFFFFFF for VAT write-once volumes
    sec[80..84].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    sec[84..88].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    // SizeTable[2] at 88..96
    sec[88..92].copy_from_slice(&partition_length.to_le_bytes());
    sec[92..96].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());

    // ImplementationUse (46 bytes at 96..142)
    write_regid(&mut sec[96..128], 0, IMPL_IDENT, &impl_id_suffix_macos());
    sec[128..132].copy_from_slice(&0u32.to_le_bytes()); // NumberOfFiles
    sec[132..136].copy_from_slice(&1u32.to_le_bytes()); // NumberOfDirectories
    sec[136..138].copy_from_slice(&UDF_REV_201.to_le_bytes()); // MinUDFReadRevision
    sec[138..140].copy_from_slice(&UDF_REV_201.to_le_bytes()); // MinUDFWriteRevision
    sec[140..142].copy_from_slice(&UDF_REV_201.to_le_bytes()); // MaxUDFWriteRevision

    let crc_len = (142 - 16) as u16;
    DescriptorTag::stamp(
        &mut sec,
        tag_id::LOGICAL_VOLUME_INTEGRITY_DESC,
        UDF_DESC_VERSION_3,
        tag_serial,
        crc_len,
        tag_loc,
    );
    sec
}

pub fn build_avdp_sector(
    tag_loc: u32,
    tag_serial: u16,
    mvds: ExtentAd,
    rvds: ExtentAd,
) -> [u8; SECTOR_SIZE] {
    let mut sec = [0u8; SECTOR_SIZE];
    mvds.write(&mut sec[16..24]);
    rvds.write(&mut sec[24..32]);
    DescriptorTag::stamp(
        &mut sec,
        tag_id::ANCHOR_VOLUME_DESC_PTR,
        UDF_DESC_VERSION_3,
        tag_serial,
        512 - 16,
        tag_loc,
    );
    sec
}

pub fn build_fsd_sector(
    tag_loc: u32,
    tag_serial: u16,
    volume_label: &str,
    root_icb: LongAd,
    ts: UdfTimestamp,
) -> [u8; SECTOR_SIZE] {
    let mut sec = [0u8; SECTOR_SIZE];
    ts.write(&mut sec[16..28]); // RecordingDateAndTime
    sec[28..30].copy_from_slice(&3u16.to_le_bytes()); // InterchangeLevel = 3
    sec[30..32].copy_from_slice(&3u16.to_le_bytes()); // MaxInterchangeLevel = 3
    sec[32..36].copy_from_slice(&1u32.to_le_bytes()); // CharacterSetList = 1
    sec[36..40].copy_from_slice(&1u32.to_le_bytes()); // MaxCharacterSetList = 1
    sec[40..44].copy_from_slice(&0u32.to_le_bytes()); // FileSetNumber = 0
    sec[44..48].copy_from_slice(&0u32.to_le_bytes()); // FileSetDescriptorNumber = 0
    write_osta_charspec(&mut sec[48..112]); // LogicalVolumeIdentifierCharacterSet
    write_dstring(&mut sec[112..240], volume_label); // LogicalVolumeIdentifier[128]
    write_osta_charspec(&mut sec[240..304]); // FileSetCharacterSet
    write_dstring(&mut sec[304..336], volume_label); // FileSetIdentifier[32]
    // CopyrightFileIdentifier (336..368) & AbstractFileIdentifier (368..400) = 0
    root_icb.write(&mut sec[400..416]); // RootDirectoryICB
    write_regid(&mut sec[416..448], 0, OSTA_DOMAIN_IDENT, &domain_suffix_udf201());
    // NextExtent (448..464) = 0, SystemStreamDirectoryICB (464..480) = 0

    DescriptorTag::stamp(
        &mut sec,
        tag_id::FILE_SET_DESC,
        UDF_DESC_VERSION_3,
        tag_serial,
        512 - 16,
        tag_loc,
    );
    sec
}

/// Parsed Partition + Logical Volume metadata from MVDS/RVDS.
#[derive(Debug, Clone)]
pub struct VolumeDescriptors {
    pub volume_label: String,
    pub volume_set_id: String,
    pub pvd_recording_time: [u8; 12],
    pub logical_block_size: u32,
    pub partition_start: u32,
    pub partition_length: u32,
    pub partition_access_type: u32,
    pub physical_part_ref: u16,
    pub virtual_part_ref: Option<u16>,
    pub fsd_location: LongAd,
    pub integrity_extent: ExtentAd,
    pub mvds_extent: ExtentAd,
    pub rvds_extent: ExtentAd,
    pub tag_serial: u16,
}

pub fn parse_vds_sectors(
    sectors: &[[u8; SECTOR_SIZE]],
    mvds_extent: ExtentAd,
    rvds_extent: ExtentAd,
) -> Result<VolumeDescriptors> {
    let mut partition_start = None;
    let mut partition_length = None;
    let mut partition_access_type = 0u32;
    let mut volume_label = None;
    let mut volume_set_id = String::new();
    let mut pvd_recording_time = [0u8; 12];
    let mut logical_block_size = SECTOR_SIZE as u32;
    let mut physical_part_ref = 0u16;
    let mut virtual_part_ref = None;
    let mut fsd_location = None;
    let mut integrity_extent = ExtentAd::default();
    let mut tag_serial = 1u16;

    for sec in sectors {
        let Some(tag) = DescriptorTag::parse(sec) else {
            continue;
        };
        tag_serial = tag.tag_serial_number;
        match tag.tag_id {
            tag_id::TERMINATING_DESC => break,
            tag_id::PRIMARY_VOLUME_DESC => {
                if let Ok(vsid) = read_dstring(&sec[72..200]) {
                    volume_set_id = vsid;
                }
                pvd_recording_time.copy_from_slice(&sec[376..388]);
            }
            tag_id::PARTITION_DESC => {
                partition_access_type = u32::from_le_bytes(sec[184..188].try_into().unwrap());
                partition_start = Some(u32::from_le_bytes(sec[188..192].try_into().unwrap()));
                partition_length = Some(u32::from_le_bytes(sec[192..196].try_into().unwrap()));
            }
            tag_id::LOGICAL_VOLUME_DESC => {
                volume_label = Some(read_dstring(&sec[84..212])?);
                logical_block_size = u32::from_le_bytes(sec[212..216].try_into().unwrap());
                fsd_location = Some(LongAd::parse(&sec[248..264]));
                let map_table_len = u32::from_le_bytes(sec[264..268].try_into().unwrap()) as usize;
                let num_maps = u32::from_le_bytes(sec[268..272].try_into().unwrap());
                integrity_extent = ExtentAd::parse(&sec[432..440]);

                let mut off = 440usize;
                let end = (440 + map_table_len).min(SECTOR_SIZE);
                for map_idx in 0..num_maps {
                    if off + 2 > end {
                        break;
                    }
                    let mtype = sec[off];
                    let mlen = sec[off + 1] as usize;
                    if mlen == 0 || off + mlen > end {
                        break;
                    }
                    if mtype == 1 {
                        physical_part_ref = map_idx as u16;
                    } else if mtype == 2 && mlen >= 38 {
                        let type_id = &sec[off + 5..off + 28];
                        if type_id.starts_with(UDF_VIRTUAL_PART_IDENT) {
                            virtual_part_ref = Some(map_idx as u16);
                        }
                    }
                    off += mlen;
                }
            }
            _ => {}
        }
    }

    Ok(VolumeDescriptors {
        volume_label: volume_label.ok_or_else(|| UdfError::InvalidUdf("Missing LVD in VDS".into()))?,
        volume_set_id,
        pvd_recording_time,
        logical_block_size,
        partition_start: partition_start
            .ok_or_else(|| UdfError::InvalidUdf("Missing PD in VDS".into()))?,
        partition_length: partition_length.unwrap_or(0),
        partition_access_type,
        physical_part_ref,
        virtual_part_ref,
        fsd_location: fsd_location.ok_or_else(|| UdfError::InvalidUdf("Missing FSD in LVD".into()))?,
        integrity_extent,
        mvds_extent,
        rvds_extent,
        tag_serial,
    })
}

/// Extract Root Directory ICB from a File Set Descriptor (Tag 256) sector.
pub fn parse_fsd_root_icb(sec: &[u8]) -> Result<LongAd> {
    let tag = DescriptorTag::parse(sec)
        .ok_or_else(|| UdfError::InvalidUdf("Invalid FSD descriptor tag".into()))?;
    if tag.tag_id != tag_id::FILE_SET_DESC {
        return Err(UdfError::InvalidUdf(format!(
            "Expected FSD tag 256, got {}",
            tag.tag_id
        )));
    }
    Ok(LongAd::parse(&sec[400..416]))
}

/// Helper to reference LbAddr cleanly when building ICBs.
pub fn make_virtual_icb_ad(v_lbn: u32, virtual_part_ref: u16, unique_id: u64) -> LongAd {
    let _ = LbAddr {
        lbn: v_lbn,
        partition_ref: virtual_part_ref,
    };
    LongAd::new_with_unique_id(
        SECTOR_SIZE as u32,
        v_lbn,
        virtual_part_ref,
        (unique_id & 0xFFFF_FFFF) as u32,
    )
}
