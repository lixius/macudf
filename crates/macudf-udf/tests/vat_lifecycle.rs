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
