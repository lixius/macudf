use macudf_mmc::{MockMediaKind, MockOpticalDevice};
use macudf_udf::{StagedOp, UdfError, UdfVolume};

#[test]
fn cdr_with_linking_gap_full_vat_lifecycle() {
    // Simulate a real CD-R with 7-sector unreadable linking gaps between every commit!
    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
    let mut vol = UdfVolume::format_blank(dev, "CD_TEST_中文").expect("format blank CD-R");

    // Verify empty root
    assert!(vol.list_dir("/", false).unwrap().is_empty());

    // Batch 1: create nested dirs + inline small file + multi-sector file + Unicode filename
    let big_payload: Vec<u8> = (0..(100 * 1024)).map(|i| (i % 251) as u8).collect();
    vol.commit_batch(&[
        StagedOp::Mkdir {
            path: "/docs".into(),
        },
        StagedOp::Mkdir {
            path: "/docs/2026年笔记".into(),
        },
        StagedOp::WriteFile {
            path: "/readme.txt".into(),
            data: b"Hello CD-R VAT!".to_vec(),
        },
        StagedOp::WriteFile {
            path: "/docs/2026年笔记/报告.bin".into(),
            data: big_payload.clone(),
        },
    ])
    .expect("commit batch 1");

    // Verify linking sectors were inserted after format and batch 1
    assert!(
        vol.device().linking_sectors().len() >= 14,
        "CD-R linking gaps should be simulated"
    );

    // Re-open from scratch to prove cold-mount VAT scanning works across linking gaps!
    let dev = vol.into_device();
    let mut vol = UdfVolume::open(dev).expect("reopen CD-R after batch 1");
    assert_eq!(vol.info().unwrap().label, "CD_TEST_中文");
    assert_eq!(vol.read_file("/readme.txt").unwrap(), b"Hello CD-R VAT!");
    assert_eq!(vol.read_file("/docs/2026年笔记/报告.bin").unwrap(), big_payload);

    // Batch 2: overwrite existing file + delete file (delete marker) + add new file
    vol.commit_batch(&[
        StagedOp::WriteFile {
            path: "/readme.txt".into(),
            data: b"Updated content v2!".to_vec(),
        },
        StagedOp::Delete {
            path: "/docs/2026年笔记/报告.bin".into(),
        },
        StagedOp::WriteFile {
            path: "/docs/extra.txt".into(),
            data: b"Appended later".to_vec(),
        },
    ])
    .expect("commit batch 2");

    // Re-open cold again!
    let dev = vol.into_device();
    let mut vol = UdfVolume::open(dev).expect("reopen CD-R after batch 2");

    assert_eq!(vol.read_file("/readme.txt").unwrap(), b"Updated content v2!");
    assert_eq!(vol.read_file("/docs/extra.txt").unwrap(), b"Appended later");
    assert!(matches!(
        vol.read_file("/docs/2026年笔记/报告.bin"),
        Err(UdfError::NotFound(_))
    ));

    // Normal ls hides deleted entry, while ls --all exposes the delete marker!
    let visible = vol.list_dir("/docs/2026年笔记", false).unwrap();
    assert!(visible.is_empty());
    let all = vol.list_dir("/docs/2026年笔记", true).unwrap();
    assert_eq!(all.len(), 1);
    assert!(all[0].deleted);
    assert_eq!(all[0].name, "报告.bin");

    // Re-creating a file with the same deleted name works seamlessly!
    vol.write_file("/docs/2026年笔记/报告.bin", b"Reborn!".to_vec())
        .expect("recreate deleted file");
    assert_eq!(vol.read_file("/docs/2026年笔记/报告.bin").unwrap(), b"Reborn!");
}

#[test]
fn dvdr_ecc_padded_many_files_multi_sector_dir_and_vat() {
    // Test > 450 files so BOTH directory FID stream AND VAT spill out of inline into external sectors!
    let dev = MockOpticalDevice::new_memory(MockMediaKind::DvdR { ecc_pad: true }, 32_768);
    let mut vol = UdfVolume::format_blank(dev, "DVDR_LARGE").expect("format blank DVD-R");

    let mut ops = Vec::new();
    for i in 0..460 {
        ops.push(StagedOp::WriteFile {
            path: format!("/file_{i:04}.txt"),
            data: format!("content #{i}").into_bytes(),
        });
    }
    vol.commit_batch(&ops).expect("commit 460 files");

    // Reopen cold and verify multi-sector external VAT + multi-sector external directory!
    let dev = vol.into_device();
    assert_eq!(dev.nwa() % 16, 0, "DVD-R NWA must stay 16-sector ECC aligned");
    let mut vol = UdfVolume::open(dev).expect("reopen DVD-R with external VAT");

    let info = vol.info().unwrap();
    assert_eq!(info.num_files, 460);
    assert!(info.vat_entries >= 462);

    let list = vol.list_dir("/", false).unwrap();
    assert_eq!(list.len(), 460);
    assert_eq!(vol.read_file("/file_0000.txt").unwrap(), b"content #0");
    assert_eq!(vol.read_file("/file_0459.txt").unwrap(), b"content #459");

    // Delete 10 files and verify
    let del_ops: Vec<StagedOp> = (100..110)
        .map(|i| StagedOp::Delete {
            path: format!("/file_{i:04}.txt"),
        })
        .collect();
    vol.commit_batch(&del_ops).expect("delete 10 files");

    let dev = vol.into_device();
    let mut vol = UdfVolume::open(dev).expect("reopen after deleting 10 files");
    assert_eq!(vol.list_dir("/", false).unwrap().len(), 450);
    assert_eq!(vol.list_dir("/", true).unwrap().len(), 460);
    assert!(matches!(
        vol.read_file("/file_0105.txt"),
        Err(UdfError::NotFound(_))
    ));
}

#[test]
fn long_utf16_filename_rejected_without_corrupting_directory() {
    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 16_384);
    let mut vol = UdfVolume::format_blank(dev, "NAME_LIMIT").unwrap();
    let nwa_before = vol.info().unwrap().next_writable_address;

    // 140 ASCII + curly apostrophe -> CS0 UTF-16 = 1 + 2*150 = 301 bytes (> 255 L_FI max)
    let too_long = format!("/{}\u{2019}s notes.pdf", "a".repeat(140));
    let err = vol.write_file(&too_long, b"x".to_vec()).unwrap_err();
    assert!(matches!(err, UdfError::NameTooLong(_)));

    // Disc must NOT have been written at all and root directory stays healthy!
    assert_eq!(vol.info().unwrap().next_writable_address, nwa_before);
    assert!(vol.list_dir("/", false).unwrap().is_empty());

    // Exact boundary: 127 CJK chars -> CS0 UTF-16 = 1 + 2*127 = 255 bytes -> allowed!
    let exact_max = format!("/{}", "测".repeat(127));
    vol.write_file(&exact_max, b"ok".to_vec()).unwrap();
    let dev = vol.into_device();
    let mut cold = UdfVolume::open(dev).unwrap();
    assert_eq!(cold.read_file(&exact_max).unwrap(), b"ok");
}

#[test]
fn commit_preflight_rejects_out_of_space_before_burning_any_sector() {
    // Tiny disc: 320 sectors total (~272 header + ~48 free sectors)
    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 320);
    let mut vol = UdfVolume::format_blank(dev, "TINY_DISC").unwrap();
    let nwa_before = vol.info().unwrap().next_writable_address;

    // Try writing 200 KiB (~100 sectors) — far larger than remaining free sectors
    let err = vol
        .write_file("/too_big.bin", vec![0xAB; 200 * 1024])
        .unwrap_err();
    assert!(matches!(err, UdfError::NoSpace { .. }));

    // NWA must NOT have moved — zero wasted WORM sectors!
    assert_eq!(vol.info().unwrap().next_writable_address, nwa_before);

    // Disc remains completely readable and still accepts small files
    vol.write_file("/small.txt", b"fits".to_vec()).unwrap();
    let mut cold = UdfVolume::open(vol.into_device()).unwrap();
    assert_eq!(cold.read_file("/small.txt").unwrap(), b"fits");
}

#[test]
fn interrupted_burn_deep_vat_recovery_cdr_with_linking_gaps() {
    use macudf_mmc::OpticalDevice;

    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
    let mut vol = UdfVolume::format_blank(dev, "RECOVER").unwrap();
    vol.write_file("/x.txt", b"survived power loss!".to_vec())
        .unwrap();

    // Simulate an interrupted burn writing 300 sectors of raw file payload with NO trailing VAT
    // (> 128 sectors past the previous VAT, with a real CD-R 7-sector linking gap in between!)
    let mut dev = vol.into_device();
    let nwa = dev.nwa();
    dev.write_sectors(nwa, &vec![0xAAu8; 300 * 2048]).unwrap();

    let mut recovered = UdfVolume::open(dev).expect("deep scan must recover previous VAT");
    let info = recovered.info().unwrap();
    assert!(info.recovered_from_interrupted_burn);
    assert_eq!(recovered.read_file("/x.txt").unwrap(), b"survived power loss!");
}

#[test]
fn range_read_matches_exact_slices_across_sector_and_chunk_boundaries() {
    let dev = MockOpticalDevice::new_memory(MockMediaKind::DvdR { ecc_pad: true }, 16_384);
    let mut vol = UdfVolume::format_blank(dev, "RANGE_READ").unwrap();

    let big: Vec<u8> = (0..(260 * 1024))
        .map(|i| ((i * 17 + (i >> 8) * 31) & 0xFF) as u8)
        .collect();
    vol.write_file("/big.bin", big.clone()).unwrap();
    vol.write_file("/tiny.txt", b"inline payload".to_vec())
        .unwrap();

    let entries = vol.list_dir("/", false).unwrap();
    let big_v = entries.iter().find(|e| e.name == "big.bin").unwrap().virtual_lbn;
    let tiny_v = entries.iter().find(|e| e.name == "tiny.txt").unwrap().virtual_lbn;

    // Inline file slices
    assert_eq!(vol.read_file_range_by_v_lbn(tiny_v, 0, 6).unwrap(), b"inline");
    assert_eq!(vol.read_file_range_by_v_lbn(tiny_v, 7, 100).unwrap(), b"payload");
    assert!(vol.read_file_range_by_v_lbn(tiny_v, 100, 10).unwrap().is_empty());

    // Multi-sector file slices: start, straddling 2048B boundary, straddling 64 KiB boundary, tail, past EOF
    for &(off, len) in &[
        (0usize, 13usize),
        (2040, 25),
        (65_500, 100),
        (131_072, 70_000),
        (big.len() - 50, 200),
        (big.len(), 64),
    ] {
        let got = vol.read_file_range_by_v_lbn(big_v, off as u64, len).unwrap();
        let expected = if off >= big.len() {
            &[][..]
        } else {
            &big[off..(off + len).min(big.len())]
        };
        assert_eq!(got, expected, "mismatch at off={off}, len={len}");
    }
}

#[test]
fn deep_vat_scan_ignores_vat_sector_inside_file_payload() {
    use macudf_mmc::OpticalDevice;

    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 16_384);
    let mut vol = UdfVolume::format_blank(dev, "DEEP_PAYLOAD").unwrap();
    vol.write_file("/real.txt", b"real".to_vec()).unwrap();
    let old_vat_lba = vol.info().unwrap().vat_icb_lba.unwrap();
    let old_vat_sector = vol.device().read_sector(old_vat_lba).unwrap();

    // Burn a file payload containing a verbatim copy of the older VAT sector, then burn /later.txt
    let mut image = vec![0x11u8; 40 * 2048];
    image[20 * 2048..21 * 2048].copy_from_slice(&old_vat_sector);
    vol.write_file("/backup.img", image).unwrap();
    vol.write_file("/later.txt", b"later".to_vec()).unwrap();

    // Simulate an interrupted burn (> 128 sectors) whose raw payload ALSO contains the old VAT sector
    let mut dev = vol.into_device();
    let nwa = dev.nwa();
    let mut junk = vec![0x22u8; 300 * 2048];
    junk[150 * 2048..151 * 2048].copy_from_slice(&old_vat_sector);
    dev.write_sectors(nwa, &junk).unwrap();

    let mut recovered = UdfVolume::open(dev).expect("deep VAT recovery must succeed");
    assert!(recovered.info().unwrap().recovered_from_interrupted_burn);
    let names: Vec<String> = recovered
        .list_dir("/", false)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert!(
        names.contains(&"later.txt".to_string()),
        "deep scan must ignore stale VAT embedded in file payload (got {names:?})"
    );
    assert_eq!(recovered.read_file("/later.txt").unwrap(), b"later");
}

#[test]
fn two_discs_formatted_with_identical_label_have_distinct_fingerprints() {
    let d1 = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
    let v1 = UdfVolume::format_blank(d1, "BACKUP").unwrap();
    let d2 = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
    let v2 = UdfVolume::format_blank(d2, "BACKUP").unwrap();
    assert_ne!(
        v1.volume_fingerprint(),
        v2.volume_fingerprint(),
        "two separately formatted discs must never collide on staging fingerprint"
    );
}
