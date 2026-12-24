use macudf_mmc::{MockMediaKind, MockOpticalDevice};
use macudf_udf::UdfVolume;
use macudf_vfs::{OverlayFs, ROOT_INO};

#[test]
fn overlay_staging_junk_filter_rename_delete_and_single_vat_commit() {
    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
    let mut vol = UdfVolume::format_blank(dev, "OVERLAY_TEST").unwrap();
    vol.write_file("/keep.txt", b"original keep".to_vec()).unwrap();
    vol.write_file("/to_delete.txt", b"bye bye".to_vec()).unwrap();
    vol.write_file("/to_move.txt", b"moving payload 12345".to_vec()).unwrap();
    vol.mkdir("/old_dir").unwrap();
    vol.write_file("/old_dir/inside.txt", b"nested".to_vec()).unwrap();

    let mut ov = OverlayFs::open(vol).unwrap();
    assert!(!ov.pending_summary().is_dirty());

    // 1. Simulate macOS Finder writing junk files — must NOT mark volume dirty!
    let ds = ov.create(ROOT_INO, ".DS_Store").unwrap();
    ov.write(ds.ino, 0, b"Bud1_junk_data").unwrap();
    let ad = ov.create(ROOT_INO, "._keep.txt").unwrap();
    ov.write(ad.ino, 0, b"AppleDoubleResourceFork").unwrap();
    assert!(
        !ov.pending_summary().is_dirty(),
        "macOS junk files must stay ephemeral and never dirty the optical disc!"
    );
    assert_eq!(ov.read(ds.ino, 0, 100).unwrap(), b"Bud1_junk_data");

    // 2. Simulate Finder creating a temp file and deleting it before sync — zero burn!
    let tmp = ov.create(ROOT_INO, "scratch.tmp").unwrap();
    ov.write(tmp.ino, 0, b"temporary").unwrap();
    ov.unlink(ROOT_INO, "scratch.tmp").unwrap();

    // 3. Real mutations: mkdir, create + write file, modify existing file, rename across dirs,
    //    rename directory with children, delete existing file!
    let new_dir = ov.mkdir(ROOT_INO, "中文目录").unwrap();
    let nf = ov.create(new_dir.ino, "新文件.bin").unwrap();
    let payload: Vec<u8> = (0..50_000).map(|i| (i % 199) as u8).collect();
    ov.write(nf.ino, 0, &payload).unwrap();

    let keep_ino = ov.resolve_path_ino("/keep.txt").unwrap();
    ov.truncate(keep_ino, 0).unwrap();
    ov.write(keep_ino, 0, b"modified keep v2").unwrap();

    ov.rename(ROOT_INO, "to_move.txt", new_dir.ino, "moved.txt").unwrap();
    ov.rename(ROOT_INO, "old_dir", ROOT_INO, "renamed_dir").unwrap();
    ov.unlink(ROOT_INO, "to_delete.txt").unwrap();

    let summary = ov.pending_summary();
    assert!(summary.is_dirty());
    assert!(summary.deleted_paths.contains(&"/to_delete.txt".to_string()));

    // Commit ALL changes in ONE single VAT transaction!
    let rep = ov.sync_to_disc().unwrap();
    assert!(rep.ops_committed > 0);
    assert!(!ov.pending_summary().is_dirty());

    // Close session with CD-R 300-sector padding check
    ov.safe_eject(true, false, false).unwrap();

    // Reopen completely cold from the underlying MockOpticalDevice!
    let dev = ov.into_volume().into_device();
    assert!(dev.nwa() >= 300, "CD-R close_session must ensure >= 300 sectors");
    let mut cold = UdfVolume::open(dev).unwrap();

    // Junk files must NOT exist on the burned UDF disc!
    assert!(cold.read_file("/.DS_Store").is_err());
    assert!(cold.read_file("/._keep.txt").is_err());
    assert!(cold.read_file("/scratch.tmp").is_err());

    // Real changes MUST all exist with exact contents!
    assert_eq!(cold.read_file("/keep.txt").unwrap(), b"modified keep v2");
    assert_eq!(cold.read_file("/中文目录/新文件.bin").unwrap(), payload);
    assert_eq!(cold.read_file("/中文目录/moved.txt").unwrap(), b"moving payload 12345");
    assert_eq!(cold.read_file("/renamed_dir/inside.txt").unwrap(), b"nested");
    assert!(cold.read_file("/to_delete.txt").is_err());
    assert!(cold.read_file("/to_move.txt").is_err());

    // Delete marker is visible with include_deleted = true
    let root_all = cold.list_dir("/", true).unwrap();
    assert!(root_all.iter().any(|e| e.deleted && e.name == "to_delete.txt"));
}
