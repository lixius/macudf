use std::collections::BTreeMap;

use macudf_mmc::{MockMediaKind, MockOpticalDevice};
use macudf_udf::UdfVolume;
use macudf_vfs::{OverlayFs, ROOT_INO, VFileType, VfsError};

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

    // Rewritten dirty directories compact out deleted FIDs cleanly (no bloat or filename leakage)
    let root_all = cold.list_dir("/", true).unwrap();
    assert!(!root_all.iter().any(|e| e.name == "to_delete.txt"));
}

/// Regression tests for every Finder sync-ordering / trash / rename bug found in v0.3.1 review.
#[test]
fn regression_finder_replace_dir_type_swap_rename_and_trash() {
    // Case 1: Finder replacing folder `/a` (rm -rf /a; mkdir /a; write /a/new.txt)
    {
        let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
        let mut vol = UdfVolume::format_blank(dev, "CASE1").unwrap();
        vol.mkdir("/a").unwrap();
        vol.write_file("/a/old.txt", b"old".to_vec()).unwrap();
        let mut ov = OverlayFs::open(vol).unwrap();

        ov.unlink(ov.resolve_path_ino("/a").unwrap(), "old.txt").unwrap();
        ov.rmdir(ROOT_INO, "a").unwrap();
        let a = ov.mkdir(ROOT_INO, "a").unwrap();
        let f = ov.create(a.ino, "new.txt").unwrap();
        ov.write(f.ino, 0, b"new").unwrap();
        ov.sync_to_disc().unwrap();

        let mut cold = UdfVolume::open(ov.into_volume().into_device()).unwrap();
        assert_eq!(cold.read_file("/a/new.txt").unwrap(), b"new");
        assert!(cold.read_file("/a/old.txt").is_err());
    }

    // Case 2: Delete committed empty dir `/b`, then create regular file `/b`
    {
        let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
        let mut vol = UdfVolume::format_blank(dev, "CASE2").unwrap();
        vol.mkdir("/b").unwrap();
        let mut ov = OverlayFs::open(vol).unwrap();

        ov.rmdir(ROOT_INO, "b").unwrap();
        let f = ov.create(ROOT_INO, "b").unwrap();
        ov.write(f.ino, 0, b"file now").unwrap();
        ov.sync_to_disc().unwrap();

        let mut cold = UdfVolume::open(ov.into_volume().into_device()).unwrap();
        assert_eq!(cold.read_file("/b").unwrap(), b"file now");
    }

    // Case 3a: Rename non-empty dir `/b` over committed empty dir `/c`
    // Case 3b: Rename EMPTY dir `/e1` over committed empty dir `/e2` (previously silently deleted!)
    {
        let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
        let mut vol = UdfVolume::format_blank(dev, "CASE3").unwrap();
        vol.mkdir("/b").unwrap();
        vol.write_file("/b/keep.txt", b"keep".to_vec()).unwrap();
        vol.mkdir("/c").unwrap();
        vol.mkdir("/e1").unwrap();
        vol.mkdir("/e2").unwrap();
        let mut ov = OverlayFs::open(vol).unwrap();

        ov.rename(ROOT_INO, "b", ROOT_INO, "c").unwrap();
        ov.rename(ROOT_INO, "e1", ROOT_INO, "e2").unwrap();
        ov.sync_to_disc().unwrap();

        let mut cold = UdfVolume::open(ov.into_volume().into_device()).unwrap();
        assert_eq!(cold.read_file("/c/keep.txt").unwrap(), b"keep");
        assert!(cold.list_dir("/e2", false).unwrap().is_empty());
        let root_names: Vec<String> = cold
            .list_dir("/", false)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(root_names, vec!["c".to_string(), "e2".to_string()]);
    }

    // Case 4: Move committed folder into `.Trashes`, AND Undo Trash (Cmd+Z) before sync,
    // AND Trash + Sync + Untrash after sync!
    {
        let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
        let mut vol = UdfVolume::format_blank(dev, "CASE4").unwrap();
        vol.mkdir("/a").unwrap();
        vol.write_file("/a/old.txt", b"old".to_vec()).unwrap();
        vol.mkdir("/undo_me").unwrap();
        vol.write_file("/undo_me/stay.txt", b"stay".to_vec()).unwrap();
        let mut ov = OverlayFs::open(vol).unwrap();

        let t = ov.mkdir(ROOT_INO, ".Trashes").unwrap();
        let u = ov.mkdir(t.ino, "501").unwrap();

        // Move `/undo_me` to Trash, then Undo back to `/` before sync -> should remain intact!
        ov.rename(ROOT_INO, "undo_me", u.ino, "undo_me").unwrap();
        ov.rename(u.ino, "undo_me", ROOT_INO, "undo_me").unwrap();

        // Move `/a` to Trash and sync -> `/a` deleted on disc, no `.Trashes` error!
        ov.rename(ROOT_INO, "a", u.ino, "a").unwrap();
        ov.sync_to_disc().unwrap();

        let mut cold = UdfVolume::open(ov.into_volume().into_device()).unwrap();
        assert!(cold.list_dir("/a", false).is_err());
        assert_eq!(cold.read_file("/undo_me/stay.txt").unwrap(), b"stay");
    }

    // Case 5: Atomic save out of `.TemporaryItems` (folder + file promoted to real tree)
    {
        let dev = MockOpticalDevice::new_memory(MockMediaKind::DvdR { ecc_pad: true }, 16_384);
        let vol = UdfVolume::format_blank(dev, "CASE5").unwrap();
        let mut ov = OverlayFs::open(vol).unwrap();

        let ti = ov.mkdir(ROOT_INO, ".TemporaryItems").unwrap();
        let sub = ov.mkdir(ti.ino, "work").unwrap();
        let doc = ov.create(sub.ino, "doc.txt").unwrap();
        ov.write(doc.ino, 0, b"atomic payload").unwrap();
        assert!(!ov.pending_summary().is_dirty());

        // Move the entire folder out of `.TemporaryItems` to `/published`
        ov.rename(ti.ino, "work", ROOT_INO, "published").unwrap();
        assert!(ov.pending_summary().is_dirty());
        ov.sync_to_disc().unwrap();

        let mut cold = UdfVolume::open(ov.into_volume().into_device()).unwrap();
        assert_eq!(cold.read_file("/published/doc.txt").unwrap(), b"atomic payload");
    }
}

#[test]
fn vfs_rejects_overlong_udf_names_and_worm_cow_out_of_space_and_preserves_dirty_staging() {
    // 1. Overlong CS0 filename rejected at VFS create/mkdir/rename with ENAMETOOLONG
    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 16_384);
    let vol = UdfVolume::format_blank(dev, "GUARD").unwrap();
    let mut ov = OverlayFs::open(vol).unwrap();

    let long_utf16 = format!("{}\u{2019}s notes.pdf", "a".repeat(140));
    assert!(matches!(
        ov.create(ROOT_INO, &long_utf16),
        Err(VfsError::NameTooLong)
    ));
    assert!(matches!(
        ov.mkdir(ROOT_INO, &long_utf16),
        Err(VfsError::NameTooLong)
    ));
    let ok_f = ov.create(ROOT_INO, "ok.txt").unwrap();
    assert!(matches!(
        ov.rename(ROOT_INO, "ok.txt", ROOT_INO, &long_utf16),
        Err(VfsError::NameTooLong)
    ));

    // Draining freeze blocks mutations while allowing reads and sync_to_disc
    ov.write(ok_f.ino, 0, b"hello").unwrap();
    ov.set_draining(true);
    assert!(matches!(ov.create(ROOT_INO, "blocked.txt"), Err(VfsError::ReadOnly)));
    assert_eq!(ov.read(ok_f.ino, 0, 5).unwrap(), b"hello");
    ov.sync_to_disc().unwrap();
    ov.set_draining(false);

    // 2. WORM CoW overwrite space check: modifying 1 byte of an existing large file when remaining
    //    space is smaller than the file size MUST return NoSpace!
    let tiny = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 420);
    let mut vol = UdfVolume::format_blank(tiny, "WORM_SPACE").unwrap();
    // Write a 200 KiB (~100 sectors) file; remaining space is now < 50 sectors (< 100 KiB)
    vol.write_file("/big.bin", vec![0x55; 200 * 1024]).unwrap();
    let mut ov_tiny = OverlayFs::open(vol).unwrap();
    let big_ino = ov_tiny.resolve_path_ino("/big.bin").unwrap();
    assert!(matches!(
        ov_tiny.write(big_ino, 0, b"X"),
        Err(VfsError::NoSpace)
    ));

    // 3. Dropping an OverlayFs with uncommitted dirty data preserves staging_dir on disk!
    let dev3 = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 16_384);
    let vol3 = UdfVolume::format_blank(dev3, "DIRTY_DROP").unwrap();
    let staging_path;
    {
        let mut ov3 = OverlayFs::open(vol3).unwrap();
        staging_path = ov3.staging_dir().to_path_buf();
        let f = ov3.create(ROOT_INO, "unsaved.txt").unwrap();
        ov3.write(f.ino, 0, b"important user data").unwrap();
        // Dropped without sync!
    }
    assert!(
        staging_path.exists(),
        "staging_dir with uncommitted dirty files must be preserved on Drop!"
    );
    let _ = std::fs::remove_dir_all(&staging_path);
}

/// Deterministic zero-dependency xorshift64* PRNG for OverlayFs -> UDF property/fuzz testing.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next() as usize) % upper
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelNode {
    Dir(BTreeMap<String, ModelNode>),
    File(Vec<u8>),
}

fn read_cold_tree(vol: &mut UdfVolume<MockOpticalDevice>, path: &str) -> BTreeMap<String, ModelNode> {
    let mut map = BTreeMap::new();
    for e in vol.list_dir(path, false).unwrap() {
        let child_path = if path == "/" {
            format!("/{}", e.name)
        } else {
            format!("{}/{}", path, e.name)
        };
        if e.is_dir {
            map.insert(e.name, ModelNode::Dir(read_cold_tree(vol, &child_path)));
        } else {
            let data = vol.read_file(&child_path).unwrap();
            map.insert(e.name, ModelNode::File(data));
        }
    }
    map
}

fn read_overlay_tree(ov: &mut OverlayFs<MockOpticalDevice>, dir_ino: u64) -> BTreeMap<String, ModelNode> {
    let mut map = BTreeMap::new();
    for (cino, name, attr) in ov.readdir(dir_ino).unwrap() {
        if macudf_vfs::is_macos_junk_name(&name) {
            continue;
        }
        match attr.kind {
            VFileType::Directory => {
                map.insert(name, ModelNode::Dir(read_overlay_tree(ov, cino)));
            }
            VFileType::RegularFile => {
                let data = ov.read(cino, 0, attr.size as usize).unwrap();
                map.insert(name, ModelNode::File(data));
            }
        }
    }
    map
}

fn collect_dirs_and_files(
    ov: &OverlayFs<MockOpticalDevice>,
    dir_ino: u64,
    dirs: &mut Vec<u64>,
    entries: &mut Vec<(u64, String, u64, VFileType)>,
) {
    dirs.push(dir_ino);
    for (cino, name, attr) in ov.readdir(dir_ino).unwrap() {
        if macudf_vfs::is_macos_junk_name(&name) {
            continue;
        }
        entries.push((dir_ino, name, cino, attr.kind));
        if attr.kind == VFileType::Directory {
            collect_dirs_and_files(ov, cino, dirs, entries);
        }
    }
}

fn run_fuzz_session(media: MockMediaKind, seed: u64) {
    let mut rng = Rng(seed);
    let dev = MockOpticalDevice::new_memory(media, 65_536);
    let vol = UdfVolume::format_blank(dev, "FUZZ_DISC").unwrap();
    let mut ov = OverlayFs::open(vol).unwrap();

    let names = [
        "a", "b", "c", "d", "中文", "notes.txt", "data.bin", "dir_1", "dir_2", "f",
    ];

    // Run 6 sync rounds x 35 random POSIX mutations (including junk/trash interactions)
    for round in 0..6 {
        for step in 0..35 {
            let mut dirs = Vec::new();
            let mut entries = Vec::new();
            collect_dirs_and_files(&ov, ROOT_INO, &mut dirs, &mut entries);

            let op = rng.range(10);
            match op {
                0 | 1 => {
                    // Create file + write payload (sometimes inline <= 1832B, sometimes multi-sector > 2048B)
                    let p = dirs[rng.range(dirs.len())];
                    let name = names[rng.range(names.len())];
                    if let Ok(attr) = ov.create(p, name) {
                        let len = if rng.range(4) == 0 {
                            2048 + rng.range(4096)
                        } else {
                            rng.range(256)
                        };
                        let payload: Vec<u8> = (0..len)
                            .map(|i| ((round * 31 + step * 7 + i) & 0xFF) as u8)
                            .collect();
                        let _ = ov.write(attr.ino, 0, &payload);
                    }
                }
                2 => {
                    // Mkdir
                    let p = dirs[rng.range(dirs.len())];
                    let name = names[rng.range(names.len())];
                    let _ = ov.mkdir(p, name);
                }
                3 => {
                    // Modify or truncate existing file
                    let files: Vec<u64> = entries
                        .iter()
                        .filter(|e| e.3 == VFileType::RegularFile)
                        .map(|e| e.2)
                        .collect();
                    if !files.is_empty() {
                        let fino = files[rng.range(files.len())];
                        if rng.range(2) == 0 {
                            let new_sz = rng.range(128) as u64;
                            let _ = ov.truncate(fino, new_sz);
                        }
                        let off = rng.range(64) as u64;
                        let buf = vec![(rng.next() & 0xFF) as u8; rng.range(300)];
                        let _ = ov.write(fino, off, &buf);
                    }
                }
                4 | 5 => {
                    // Rename (same dir, cross dir, overwrite file, overwrite empty dir, or swap!)
                    if !entries.is_empty() {
                        let (sp, ref sname, _, _) = entries[rng.range(entries.len())];
                        let dp = dirs[rng.range(dirs.len())];
                        let dname = names[rng.range(names.len())];
                        let _ = ov.rename(sp, sname, dp, dname);
                    }
                }
                6 => {
                    // Unlink file
                    let files: Vec<(u64, String)> = entries
                        .iter()
                        .filter(|e| e.3 == VFileType::RegularFile)
                        .map(|e| (e.0, e.1.clone()))
                        .collect();
                    if !files.is_empty() {
                        let (p, ref n) = files[rng.range(files.len())];
                        let _ = ov.unlink(p, n);
                    }
                }
                7 => {
                    // Rmdir
                    let subdirs: Vec<(u64, String)> = entries
                        .iter()
                        .filter(|e| e.3 == VFileType::Directory)
                        .map(|e| (e.0, e.1.clone()))
                        .collect();
                    if !subdirs.is_empty() {
                        let (p, ref n) = subdirs[rng.range(subdirs.len())];
                        let _ = ov.rmdir(p, n);
                    }
                }
                8 => {
                    // Sprinkle macOS junk files (must never corrupt or leak into real tree!)
                    let p = dirs[rng.range(dirs.len())];
                    if let Ok(a) = ov.create(p, ".DS_Store") {
                        let _ = ov.write(a.ino, 0, b"junk");
                    }
                    let _ = ov.create(p, "._appledouble");
                }
                _ => {
                    // Move an entry into `.Trashes` (simulate Finder Move to Trash)
                    if !entries.is_empty() {
                        let trash_ino = match ov.resolve_path_ino("/.Trashes") {
                            Ok(i) => i,
                            Err(_) => ov.mkdir(ROOT_INO, ".Trashes").unwrap().ino,
                        };
                        let (sp, ref sname, _, _) = entries[rng.range(entries.len())];
                        let dst_name = format!("t_{round}_{step}");
                        let _ = ov.rename(sp, sname, trash_ino, &dst_name);
                    }
                }
            }
        }

        // Snapshot expected live tree from OverlayFs, sync to disc, then cold-reopen and compare!
        let expected = read_overlay_tree(&mut ov, ROOT_INO);
        ov.sync_to_disc().unwrap_or_else(|e| {
            panic!("sync_to_disc failed on seed={seed:#x} round={round}: {e}");
        });
        assert!(!ov.pending_summary().is_dirty());

        // Cold reopen every round to verify on-disc UDF + VAT matches memory tree bit-for-bit!
        let dev = ov.into_volume().into_device();
        let mut cold = UdfVolume::open(dev).unwrap_or_else(|e| {
            panic!("cold reopen failed on seed={seed:#x} round={round}: {e}");
        });
        let actual = read_cold_tree(&mut cold, "/");
        assert_eq!(
            actual, expected,
            "On-disc UDF tree diverged from OverlayFs on seed={seed:#x} round={round}"
        );

        // Re-mount OverlayFs on the cold volume for the next round!
        ov = OverlayFs::open(cold).unwrap();
    }
}

#[test]
fn fuzz_overlay_random_operations_cdr_and_dvdr() {
    run_fuzz_session(MockMediaKind::CdR { linking_gap: true }, 0xC0FFEE_0001);
    run_fuzz_session(MockMediaKind::CdR { linking_gap: true }, 0xC0FFEE_0002);
    run_fuzz_session(MockMediaKind::DvdR { ecc_pad: true }, 0xD00D_0001);
    run_fuzz_session(MockMediaKind::DvdR { ecc_pad: true }, 0xD00D_0002);
}

#[test]
fn lock_free_three_phase_sync_handles_concurrent_mutations_for_next_batch() {
    let dev = MockOpticalDevice::new_memory(MockMediaKind::DvdR { ecc_pad: true }, 16_384);
    let mut vol = UdfVolume::format_blank(dev, "LOCKFREE").unwrap();
    vol.write_file("/uncached.txt", b"on disc only".to_vec())
        .unwrap();
    let mut ov = OverlayFs::open(vol).unwrap();

    // Prime LRU read cache for `/uncached.txt`? Leave it uncached first, stage `/a.txt` v1
    let a = ov.create(ROOT_INO, "a.txt").unwrap();
    let v1_payload = vec![b'1'; 10_000];
    ov.write(a.ino, 0, &v1_payload).unwrap();

    // Phase 1: prepare sync (hands `UdfVolume` to `PreparedSync` and freezes `a.txt` v1)
    let prepared = ov.prepare_sync().unwrap().expect("dirty batch prepared");
    assert!(ov.is_sync_in_flight());

    // While Phase 2 runs without lock:
    // - Uncached OnDisc read returns Busy (never panics!)
    let uncached_ino = ov.resolve_path_ino("/uncached.txt").unwrap();
    assert!(matches!(ov.read(uncached_ino, 0, 12), Err(VfsError::Busy)));

    // - Finder concurrently overwrites `a.txt` with v2 AND creates `b.txt`!
    //   Must fork a fresh staging file without mutating the frozen v1 snapshot!
    ov.truncate(a.ino, 0).unwrap();
    ov.write(a.ino, 0, b"version-2-during-burn").unwrap();
    let b = ov.create(ROOT_INO, "b.txt").unwrap();
    ov.write(b.ino, 0, b"created-during-burn").unwrap();

    // Phase 2: execute burn completely outside `ov`!
    let completed = prepared.execute();

    // Phase 3: finish sync
    let rep1 = ov.finish_sync(completed).unwrap();
    assert!(rep1.ops_committed >= 1);
    assert!(!ov.is_sync_in_flight());

    // Batch 1 burned `a.txt` v1, while concurrent v2 & `b.txt` MUST remain dirty for Batch 2!
    assert!(ov.pending_summary().is_dirty());
    assert_eq!(ov.read(a.ino, 0, 100).unwrap(), b"version-2-during-burn");
    assert_eq!(ov.read(b.ino, 0, 100).unwrap(), b"created-during-burn");
    assert_eq!(ov.read(uncached_ino, 0, 100).unwrap(), b"on disc only");

    // Batch 2 commits v2 + `b.txt` cleanly
    ov.sync_to_disc().unwrap();
    assert!(!ov.pending_summary().is_dirty());

    let mut cold = UdfVolume::open(ov.into_volume().into_device()).unwrap();
    assert_eq!(cold.read_file("/a.txt").unwrap(), b"version-2-during-burn");
    assert_eq!(cold.read_file("/b.txt").unwrap(), b"created-during-burn");
    assert_eq!(cold.read_file("/uncached.txt").unwrap(), b"on disc only");
}

#[test]
fn persistent_staging_journal_recovers_after_simulated_crash() {
    let stage_root = std::env::temp_dir().join(format!(
        "macudf-persist-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&stage_root);

    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
    let mut vol = UdfVolume::format_blank(dev, "PERSIST_TEST").unwrap();
    vol.write_file("/existing.txt", b"old text".to_vec()).unwrap();
    vol.write_file("/obsolete.txt", b"delete me".to_vec()).unwrap();

    // Session 1: stage mutations then drop WITHOUT syncing (simulating crash / SIGKILL)
    let dev_after_crash = {
        let mut ov = OverlayFs::open_persistent(vol, &stage_root).unwrap();
        let docs = ov.mkdir(ROOT_INO, "docs").unwrap();
        let rep = ov.create(docs.ino, "report.txt").unwrap();
        ov.write(rep.ino, 0, b"unsynced valuable report").unwrap();

        let ex = ov.resolve_path_ino("/existing.txt").unwrap();
        ov.truncate(ex, 0).unwrap();
        ov.write(ex, 0, b"updated text").unwrap();

        ov.unlink(ROOT_INO, "obsolete.txt").unwrap();
        ov.into_volume().into_device()
    };

    // Session 2: reopen same disc with same persistent staging root -> auto-recovers all changes!
    let vol2 = UdfVolume::open(dev_after_crash).unwrap();
    let mut ov2 = OverlayFs::open_persistent(vol2, &stage_root).unwrap();
    assert!(ov2.recovered_pending_count() >= 3);
    assert!(ov2.pending_summary().is_dirty());

    let rep_ino = ov2.resolve_path_ino("/docs/report.txt").unwrap();
    assert_eq!(ov2.read(rep_ino, 0, 100).unwrap(), b"unsynced valuable report");
    let ex_ino = ov2.resolve_path_ino("/existing.txt").unwrap();
    assert_eq!(ov2.read(ex_ino, 0, 100).unwrap(), b"updated text");
    assert!(ov2.resolve_path_ino("/obsolete.txt").is_err());

    // Recovered changes must be explicitly confirmed before prepare_sync/sync_to_disc will burn!
    assert!(ov2.is_awaiting_recovery_confirm());
    assert!(matches!(ov2.sync_to_disc(), Err(VfsError::InvalidInput(_))));

    // Now confirm and sync recovered changes to optical disc and verify cold!
    ov2.confirm_recovered_pending();
    assert!(!ov2.is_awaiting_recovery_confirm());
    ov2.sync_to_disc().unwrap();
    assert!(!ov2.pending_summary().is_dirty());

    let mut cold = UdfVolume::open(ov2.into_volume().into_device()).unwrap();
    assert_eq!(
        cold.read_file("/docs/report.txt").unwrap(),
        b"unsynced valuable report"
    );
    assert_eq!(cold.read_file("/existing.txt").unwrap(), b"updated text");
    assert!(cold.read_file("/obsolete.txt").is_err());

    let _ = std::fs::remove_dir_all(&stage_root);
}

#[test]
fn journal_v2_handles_delete_recreate_swap_rename_cross_disc_and_vat_mismatch() {
    use std::time::Duration;

    let stage_root = |tag: &str| {
        let p = std::env::temp_dir().join(format!("macudf-v041-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    };

    // Case A: Delete committed /a.txt and create a NEW /a.txt, crash, recover, sync
    {
        let root = stage_root("del-recreate");
        let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
        let mut vol = UdfVolume::format_blank(dev, "J_A").unwrap();
        vol.write_file("/a.txt", b"OLD".to_vec()).unwrap();
        let dev = {
            let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
            ov.unlink(ROOT_INO, "a.txt").unwrap();
            let f = ov.create(ROOT_INO, "a.txt").unwrap();
            ov.write(f.ino, 0, b"NEW CONTENT").unwrap();
            ov.into_volume().into_device()
        };
        let mut ov2 = OverlayFs::open_persistent(UdfVolume::open(dev).unwrap(), &root).unwrap();
        assert!(
            ov2.last_write_instant().is_none(),
            "recovered pending changes must NOT auto-burn before user confirmation"
        );
        let ino = ov2.resolve_path_ino("/a.txt").unwrap();
        assert_eq!(ov2.read(ino, 0, 100).unwrap(), b"NEW CONTENT");
        assert!(ov2.is_awaiting_recovery_confirm());
        ov2.confirm_recovered_pending();
        ov2.sync_to_disc().unwrap();
        let mut cold = UdfVolume::open(ov2.into_volume().into_device()).unwrap();
        assert_eq!(cold.read_file("/a.txt").unwrap(), b"NEW CONTENT");
        let _ = std::fs::remove_dir_all(&root);
    }

    // Case B: Swap rename a <-> b on committed files, crash, recover, sync
    {
        let root = stage_root("swap-rename");
        let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
        let mut vol = UdfVolume::format_blank(dev, "J_B").unwrap();
        vol.write_file("/a", b"AAA".to_vec()).unwrap();
        vol.write_file("/b", b"BBB".to_vec()).unwrap();
        let dev = {
            let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
            ov.rename(ROOT_INO, "a", ROOT_INO, "tmp").unwrap();
            ov.rename(ROOT_INO, "b", ROOT_INO, "a").unwrap();
            ov.rename(ROOT_INO, "tmp", ROOT_INO, "b").unwrap();
            ov.into_volume().into_device()
        };
        let mut ov2 = OverlayFs::open_persistent(UdfVolume::open(dev).unwrap(), &root).unwrap();
        let a = ov2.resolve_path_ino("/a").unwrap();
        let b = ov2.resolve_path_ino("/b").unwrap();
        assert_eq!(ov2.read(a, 0, 10).unwrap(), b"BBB");
        assert_eq!(ov2.read(b, 0, 10).unwrap(), b"AAA");
        ov2.confirm_recovered_pending();
        ov2.sync_to_disc().unwrap();
        let mut cold = UdfVolume::open(ov2.into_volume().into_device()).unwrap();
        assert_eq!(cold.read_file("/a").unwrap(), b"BBB");
        assert_eq!(cold.read_file("/b").unwrap(), b"AAA");
        let _ = std::fs::remove_dir_all(&root);
    }

    // Case C: Cross-disc fingerprint isolation (same label & capacity, formatted back-to-back)
    {
        let root = stage_root("fp-iso");
        let d1 = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
        let v1 = UdfVolume::format_blank(d1, "BACKUP").unwrap();
        {
            let mut ov = OverlayFs::open_persistent(v1, &root).unwrap();
            let f = ov.create(ROOT_INO, "secret_from_disc_A.txt").unwrap();
            ov.write(f.ino, 0, b"disc A private data").unwrap();
        }
        let d2 = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
        let v2 = UdfVolume::format_blank(d2, "BACKUP").unwrap();
        let ov2 = OverlayFs::open_persistent(v2, &root).unwrap();
        assert!(ov2.resolve_path_ino("/secret_from_disc_A.txt").is_err());
        assert!(!ov2.pending_summary().is_dirty());
        drop(ov2);
        let _ = std::fs::remove_dir_all(&root);
    }

    // Case D: External VAT advancement mismatch skips stale journal AND preserves staging_dir
    {
        let root = stage_root("vat-mismatch");
        let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
        let mut vol = UdfVolume::format_blank(dev, "MISMATCH").unwrap();
        vol.write_file("/base.txt", b"base".to_vec()).unwrap();
        let (dev, stage_dir) = {
            let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
            let sd = ov.staging_dir().to_path_buf();
            let f = ov.create(ROOT_INO, "stale_pending.txt").unwrap();
            ov.write(f.ino, 0, b"should not auto-apply").unwrap();
            (ov.into_volume().into_device(), sd)
        };
        // Simulate disc modified externally (e.g. Windows) so VAT LBA advances
        let mut ext_vol = UdfVolume::open(dev).unwrap();
        ext_vol
            .write_file("/from_windows.txt", b"win".to_vec())
            .unwrap();
        let dev_after_win = ext_vol.into_device();

        {
            let ov2 =
                OverlayFs::open_persistent(UdfVolume::open(dev_after_win).unwrap(), &root).unwrap();
            assert!(ov2.journal_mismatch());
            assert_eq!(ov2.recovered_pending_count(), 0);
            assert!(ov2.resolve_path_ino("/from_windows.txt").is_ok());
            assert!(ov2.resolve_path_ino("/stale_pending.txt").is_err());
        }
        // Staging directory with archived mismatch manifest & staged file must still be preserved!
        assert!(stage_dir.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    // Case E: Active-copy guard (open write handles + quiet window + drain race flag)
    {
        let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 16_384);
        let vol = UdfVolume::format_blank(dev, "ACTIVE_CP").unwrap();
        let mut ov = OverlayFs::open(vol).unwrap();
        assert!(!ov.is_actively_writing(Duration::from_secs(2)));
        ov.inc_open_write_handles();
        assert!(ov.is_actively_writing(Duration::ZERO));
        ov.dec_open_write_handles();
        assert!(!ov.is_actively_writing(Duration::ZERO));

        ov.set_draining(true);
        assert!(matches!(
            ov.create(ROOT_INO, "raced.txt"),
            Err(VfsError::ReadOnly)
        ));
        assert!(ov.take_drain_write_rejected());
        assert!(!ov.take_drain_write_rejected());
    }
}

#[test]
fn deep_recovered_disc_mounts_read_only_in_overlay() {
    use macudf_mmc::OpticalDevice;

    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
    let mut vol = UdfVolume::format_blank(dev, "RO_RECOVER").unwrap();
    vol.write_file("/safe.txt", b"safe data".to_vec()).unwrap();

    let mut dev = vol.into_device();
    let nwa = dev.nwa();
    dev.write_sectors(nwa, &vec![0xAAu8; 300 * 2048]).unwrap();

    let recovered = UdfVolume::open(dev).unwrap();
    let mut ov = OverlayFs::open(recovered).unwrap();
    assert!(ov.is_read_only());
    let ino = ov.resolve_path_ino("/safe.txt").unwrap();
    assert_eq!(ov.read(ino, 0, 100).unwrap(), b"safe data");
    assert!(matches!(
        ov.create(ROOT_INO, "blocked.txt"),
        Err(VfsError::ReadOnly)
    ));
    assert!(matches!(ov.sync_to_disc(), Err(VfsError::ReadOnly)));
}

#[test]
fn prepared_sync_panic_recovers_volume_and_faults_read_only() {
    use macudf_mmc::{
        BurnProgress, CloseFunction, DiscInfo, DriveConfiguration, InquiryData, MediaProfile,
        OpticalDevice, Result as MmcResult, TrackInfo, WriteParameters,
    };
    use std::sync::Arc;

    struct PanicOnWriteDevice {
        inner: MockOpticalDevice,
        arm_panic: bool,
    }
    impl OpticalDevice for PanicOnWriteDevice {
        fn inquiry(&mut self) -> MmcResult<InquiryData> {
            self.inner.inquiry()
        }
        fn test_unit_ready(&mut self) -> MmcResult<()> {
            self.inner.test_unit_ready()
        }
        fn get_configuration(&mut self) -> MmcResult<DriveConfiguration> {
            self.inner.get_configuration()
        }
        fn read_disc_info(&mut self) -> MmcResult<DiscInfo> {
            self.inner.read_disc_info()
        }
        fn read_track_info(&mut self, t: u32) -> MmcResult<TrackInfo> {
            self.inner.read_track_info(t)
        }
        fn read_capacity(&mut self) -> MmcResult<(u32, u32)> {
            self.inner.read_capacity()
        }
        fn read_write_params(&mut self) -> MmcResult<WriteParameters> {
            self.inner.read_write_params()
        }
        fn set_write_params_incremental(&mut self, m: MediaProfile) -> MmcResult<()> {
            self.inner.set_write_params_incremental(m)
        }
        fn read_sectors(&mut self, lba: u32, count: u16, buf: &mut [u8]) -> MmcResult<()> {
            self.inner.read_sectors(lba, count, buf)
        }
        fn write_sectors(&mut self, lba: u32, data: &[u8]) -> MmcResult<()> {
            if self.arm_panic {
                panic!("simulated mid-burn driver panic");
            }
            self.inner.write_sectors(lba, data)
        }
        fn synchronize_cache(&mut self) -> MmcResult<()> {
            self.inner.synchronize_cache()
        }
        fn close_track_or_session(&mut self, f: CloseFunction, t: u16) -> MmcResult<()> {
            self.inner.close_track_or_session(f, t)
        }
        fn prevent_medium_removal(&mut self, prevent: bool) -> MmcResult<()> {
            self.inner.prevent_medium_removal(prevent)
        }
        fn eject(&mut self) -> MmcResult<()> {
            self.inner.eject()
        }
        fn set_progress(&mut self, p: Option<Arc<BurnProgress>>) {
            self.inner.set_progress(p)
        }
        fn progress(&self) -> Option<Arc<BurnProgress>> {
            self.inner.progress()
        }
    }

    let inner = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 16_384);
    let dev = PanicOnWriteDevice {
        inner,
        arm_panic: false,
    };
    let mut vol = UdfVolume::format_blank(dev, "PANIC_TEST").unwrap();
    vol.device().arm_panic = true;

    let mut ov = OverlayFs::open(vol).unwrap();
    let f = ov.create(ROOT_INO, "precious.txt").unwrap();
    ov.write(f.ino, 0, b"never lose me").unwrap();

    let prepared = ov.prepare_sync().unwrap().unwrap();
    let completed = prepared.execute();
    let err = ov.finish_sync(completed).unwrap_err();
    assert!(matches!(err, VfsError::InvalidInput(_)));
    assert!(!ov.is_sync_in_flight());
    assert!(ov.is_read_only());
    // Volume was restored cleanly and staged file remains readable!
    assert_eq!(ov.read(f.ino, 0, 100).unwrap(), b"never lose me");
    let staging = ov.staging_dir().to_path_buf();
    let _vol_back = ov.into_volume();
    assert!(staging.exists());
    let _ = std::fs::remove_dir_all(&staging);
}

fn mutate_with_trash(ov: &mut OverlayFs<MockOpticalDevice>, rng: &mut Rng, tag: usize) {
    const NAMES: [&str; 10] = [
        "a", "b", "c", "中文", "x.txt", "d1", "d2", "big.bin", ".Trashes", "f",
    ];
    fn collect_all(
        ov: &OverlayFs<MockOpticalDevice>,
        ino: u64,
        dirs: &mut Vec<u64>,
        ents: &mut Vec<(u64, String, u64, VFileType)>,
    ) {
        dirs.push(ino);
        for (c, name, a) in ov.readdir(ino).unwrap() {
            ents.push((ino, name.clone(), c, a.kind));
            if a.kind == VFileType::Directory {
                collect_all(ov, c, dirs, ents);
            }
        }
    }

    let mut dirs = Vec::new();
    let mut ents = Vec::new();
    collect_all(ov, ROOT_INO, &mut dirs, &mut ents);

    match rng.range(11) {
        0 | 1 => {
            let p = dirs[rng.range(dirs.len())];
            if let Ok(a) = ov.create(p, NAMES[rng.range(NAMES.len())]) {
                let len = if rng.range(3) == 0 {
                    1800 + rng.range(6000)
                } else {
                    rng.range(300)
                };
                let data: Vec<u8> = (0..len).map(|i| (i + tag * 13) as u8).collect();
                let _ = ov.write(a.ino, 0, &data);
            }
        }
        2 => {
            let p = dirs[rng.range(dirs.len())];
            let _ = ov.mkdir(p, NAMES[rng.range(NAMES.len())]);
        }
        3 => {
            let files: Vec<_> = ents
                .iter()
                .filter(|e| e.3 == VFileType::RegularFile)
                .collect();
            if !files.is_empty() {
                let f = files[rng.range(files.len())];
                if rng.range(2) == 0 {
                    let _ = ov.truncate(f.2, rng.range(3000) as u64);
                }
                let _ = ov.write(
                    f.2,
                    rng.range(2500) as u64,
                    &vec![tag as u8; rng.range(400) + 1],
                );
            }
        }
        4 | 5 | 6 => {
            if !ents.is_empty() {
                let (sp, sn, _, _) = ents[rng.range(ents.len())].clone();
                let dp = dirs[rng.range(dirs.len())];
                let _ = ov.rename(sp, &sn, dp, NAMES[rng.range(NAMES.len())]);
            }
        }
        7 => {
            let files: Vec<_> = ents
                .iter()
                .filter(|e| e.3 == VFileType::RegularFile)
                .collect();
            if !files.is_empty() {
                let f = files[rng.range(files.len())];
                let _ = ov.unlink(f.0, &f.1.clone());
            }
        }
        8 => {
            let ds: Vec<_> = ents
                .iter()
                .filter(|e| e.3 == VFileType::Directory)
                .collect();
            if !ds.is_empty() {
                let d = ds[rng.range(ds.len())];
                let _ = ov.rmdir(d.0, &d.1.clone());
            }
        }
        9 => {
            let p = dirs[rng.range(dirs.len())];
            if let Ok(a) = ov.create(p, "._junk") {
                let _ = ov.write(a.ino, 0, b"x");
            }
        }
        _ => {
            let p = dirs[rng.range(dirs.len())];
            if let Ok(a) = ov.create(p, "f.sb-tmp") {
                let _ = ov.write(a.ino, 0, &vec![tag as u8; rng.range(3000)]);
                let _ = ov.rename(p, "f.sb-tmp", p, NAMES[rng.range(NAMES.len())]);
            }
        }
    }
}

#[test]
fn fuzz_concurrent_three_phase_and_trash_restore() {
    #[cfg(debug_assertions)]
    const SEEDS: u64 = 25;
    #[cfg(not(debug_assertions))]
    const SEEDS: u64 = 300;

    for seed in 1..=SEEDS {
        let media = if seed % 2 == 0 {
            MockMediaKind::DvdR { ecc_pad: true }
        } else {
            MockMediaKind::CdR { linking_gap: true }
        };
        let dev = MockOpticalDevice::new_memory(media, 120_000);
        let vol = UdfVolume::format_blank(dev, "FZ_CONC").unwrap();
        let mut ov = OverlayFs::open(vol).unwrap();
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);

        for round in 0..5 {
            for s in 0..25 {
                mutate_with_trash(&mut ov, &mut rng, round * 100 + s);
            }
            if let Some(p) = ov.prepare_sync().unwrap() {
                for s in 0..10 {
                    mutate_with_trash(&mut ov, &mut rng, 5000 + round * 100 + s);
                }
                let done = p.execute();
                ov.finish_sync(done).unwrap();
            }
            let expected = read_overlay_tree(&mut ov, ROOT_INO);
            ov.sync_to_disc().unwrap();
            assert!(!ov.pending_summary().is_dirty());

            let dev = ov.into_volume().into_device();
            let mut cold = UdfVolume::open(dev).unwrap();
            let actual = read_cold_tree(&mut cold, "/");
            assert_eq!(
                actual, expected,
                "concurrent 3-phase mismatch on seed={seed} round={round}"
            );
            ov = OverlayFs::open(cold).unwrap();
        }
    }
}

#[test]
fn fuzz_crash_journal_recovery_and_post_recovery_burn() {
    #[cfg(debug_assertions)]
    const SEEDS: u64 = 40;
    #[cfg(not(debug_assertions))]
    const SEEDS: u64 = 200;

    for seed in 1..=SEEDS {
        let root = std::env::temp_dir().join(format!("macudf-fzj-{}-{seed}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 60_000);
        let mut vol = UdfVolume::format_blank(dev, "FZJ").unwrap();
        vol.mkdir("/d1").unwrap();
        vol.write_file("/a", b"AAAA".to_vec()).unwrap();
        vol.write_file("/b", vec![9u8; 5000]).unwrap();
        vol.write_file("/d1/x.txt", b"xx".to_vec()).unwrap();

        let mut rng = Rng(seed.wrapping_mul(0xA24B_AED4_963E_E407) | 1);
        let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
        for s in 0..30 {
            mutate_with_trash(&mut ov, &mut rng, s);
        }
        let before = read_overlay_tree(&mut ov, ROOT_INO);
        let dev = ov.into_volume().into_device();

        let mut ov2 = OverlayFs::open_persistent(UdfVolume::open(dev).unwrap(), &root).unwrap();
        let after = read_overlay_tree(&mut ov2, ROOT_INO);
        assert_eq!(after, before, "crash-recovery mismatch on seed={seed}");

        // Also verify burning the recovered tree produces exact cold UDF output!
        if seed % 5 == 0 {
            ov2.confirm_recovered_pending();
            ov2.sync_to_disc().unwrap();
            let mut cold = UdfVolume::open(ov2.into_volume().into_device()).unwrap();
            assert_eq!(
                read_cold_tree(&mut cold, "/"),
                before,
                "post-recovery cold burn mismatch on seed={seed}"
            );
        } else {
            drop(ov2);
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn bulk_persistent_staging_avoids_quadratic_journal_rewrites() {
    #[cfg(debug_assertions)]
    const N: usize = 600;
    #[cfg(not(debug_assertions))]
    const N: usize = 3000;

    let root = std::env::temp_dir().join(format!("macudf-bulk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dev = MockOpticalDevice::new_memory(MockMediaKind::DvdR { ecc_pad: true }, 1_000_000);
    let vol = UdfVolume::format_blank(dev, "BULK_PERF").unwrap();
    let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
    let d = ov.mkdir(ROOT_INO, "photos").unwrap();

    for i in 0..N {
        let f = ov.create(d.ino, &format!("IMG_{i:05}.jpg")).unwrap();
        ov.write(f.ino, 0, &[7u8; 256]).unwrap();
    }
    assert_eq!(ov.pending_summary().added_files.len(), N);

    // Drop triggers final atomic v2 snapshot flush; reopen recovers all N files intact!
    let dev = ov.into_volume().into_device();
    let ov2 = OverlayFs::open_persistent(UdfVolume::open(dev).unwrap(), &root).unwrap();
    assert_eq!(ov2.pending_summary().added_files.len(), N);
    drop(ov2);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn interrupted_burn_readonly_reopen_keeps_staging_and_supports_export_and_vat_repair() {
    use macudf_mmc::OpticalDevice;

    let root = std::env::temp_dir().join(format!("macudf-v042-ro-keep-{}", std::process::id()));
    let export_dir =
        std::env::temp_dir().join(format!("macudf-v042-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&export_dir);

    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 16_384);
    let mut vol = UdfVolume::format_blank(dev, "RO_KEEP").unwrap();
    vol.write_file("/old.txt", b"old".to_vec()).unwrap();

    let payload = vec![5u8; 250_000];
    let mut dev = {
        let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
        let vdir = ov.mkdir(ROOT_INO, "video").unwrap();
        let f = ov.create(vdir.ino, "moved_from_mac.mov").unwrap();
        ov.write(f.ino, 0, &payload).unwrap();
        ov.into_volume().into_device() // crash with persisted journal
    };

    // Simulate interrupted burn: 250 payload sectors written, no trailing VAT
    let nwa = dev.nwa();
    dev.write_sectors(nwa, &vec![5u8; 250 * 2048]).unwrap();

    // 1. Reopen read-only: MUST preserve staging directory even after Drop (user ejects)!
    let (dev_after_ro, sd) = {
        let vol2 = UdfVolume::open(dev).unwrap();
        let ov2 = OverlayFs::open_persistent(vol2, &root).unwrap();
        assert!(ov2.is_read_only());
        assert_eq!(ov2.recovered_pending_count(), 0);
        assert_eq!(ov2.preserved_staging_count(), 1);
        assert!(ov2.can_repair_interrupted_burn());

        // Export unburned staged file with original path & filename while still read-only!
        let exported = ov2.export_staging_files(&export_dir).unwrap();
        assert_eq!(exported, 1);
        assert_eq!(
            std::fs::read(export_dir.join("video/moved_from_mac.mov")).unwrap(),
            payload
        );

        let sd = ov2.staging_dir().to_path_buf();
        (ov2.into_volume().into_device(), sd)
    };
    assert!(
        sd.join("pending_manifest.tsv").exists(),
        "read-only Drop MUST NEVER delete unconsumed staging journal or files"
    );

    // 2. Reopen again and repair VAT at NWA -> unlocks RW, recovers preserved journal (no auto-burn),
    //    and allows committing the recovered file cleanly!
    let vol3 = UdfVolume::open(dev_after_ro).unwrap();
    let mut ov3 = OverlayFs::open_persistent(vol3, &root).unwrap();
    assert!(ov3.is_read_only());
    ov3.repair_interrupted_burn_and_unlock().unwrap();
    assert!(!ov3.is_read_only());
    assert!(!ov3.can_repair_interrupted_burn());
    assert!(ov3.recovered_pending_count() >= 1);
    assert!(
        ov3.last_write_instant().is_none(),
        "recovered changes after VAT repair must wait for explicit user confirmation"
    );
    assert!(
        ov3.is_awaiting_recovery_confirm(),
        "recovered changes after VAT repair must hard-block sync until explicitly confirmed"
    );
    assert!(matches!(ov3.sync_to_disc(), Err(VfsError::InvalidInput(_))));
    let mov_ino = ov3.resolve_path_ino("/video/moved_from_mac.mov").unwrap();
    assert_eq!(ov3.read(mov_ino, 0, payload.len()).unwrap(), payload);

    // Commit recovered file onto the repaired disc and verify cold fast-path open!
    ov3.confirm_recovered_pending();
    ov3.sync_to_disc().unwrap();
    let mut cold = UdfVolume::open(ov3.into_volume().into_device()).unwrap();
    assert!(!cold.info().unwrap().recovered_from_interrupted_burn);
    assert_eq!(cold.read_file("/old.txt").unwrap(), b"old");
    assert_eq!(
        cold.read_file("/video/moved_from_mac.mov").unwrap(),
        payload
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&export_dir);
}

#[test]
fn fingerprint_same_second_distinct_and_reopen_stable_and_discard_cleans_staging() {
    let d1 = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
    let d2 = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 16_384);
    let v1 = UdfVolume::format_blank(d1, "MACUDF_DISC").unwrap();
    let v2 = UdfVolume::format_blank(d2, "MACUDF_DISC").unwrap();
    let fp1 = v1.volume_fingerprint();
    let fp2 = v2.volume_fingerprint();
    assert_ne!(fp1, fp2);
    let v1_reopen = UdfVolume::open(v1.into_device()).unwrap();
    assert_eq!(v1_reopen.volume_fingerprint(), fp1);

    // Verify discard_pending_and_preserved cleans overlay & staging files
    let root = std::env::temp_dir().join(format!("macudf-v042-discard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dev = {
        let mut ov = OverlayFs::open_persistent(v1_reopen, &root).unwrap();
        let f = ov.create(ROOT_INO, "discard_me.txt").unwrap();
        ov.write(f.ino, 0, b"temp").unwrap();
        ov.into_volume().into_device()
    };
    let sd;
    {
        let mut ov2 = OverlayFs::open_persistent(UdfVolume::open(dev).unwrap(), &root).unwrap();
        sd = ov2.staging_dir().to_path_buf();
        assert_eq!(ov2.recovered_pending_count(), 1);
        ov2.discard_pending_and_preserved().unwrap();
        assert_eq!(ov2.recovered_pending_count(), 0);
        assert!(!ov2.pending_summary().is_dirty());
        assert!(ov2.resolve_path_ino("/discard_me.txt").is_err());
    }
    assert!(!sd.exists(), "after explicit discard, Drop removes empty staging_dir");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cow_fork_leaves_zero_orphan_stage_files_after_clean_sync() {
    let root = std::env::temp_dir().join(format!("macudf-v042-cow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dev = MockOpticalDevice::new_memory(MockMediaKind::DvdR { ecc_pad: true }, 60_000);
    let vol = UdfVolume::format_blank(dev, "COW_G").unwrap();
    let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
    let f = ov.create(ROOT_INO, "video.mov").unwrap();
    ov.write(f.ino, 0, &vec![1u8; 3_000_000]).unwrap();

    // Fork a new stage file while batch 1 is in flight!
    let p = ov.prepare_sync().unwrap().unwrap();
    ov.write(f.ino, 0, b"edited during burn").unwrap();
    let done = p.execute();
    ov.finish_sync(done).unwrap();

    // Flush batch 2 cleanly
    ov.sync_to_disc().unwrap();
    assert!(!ov.pending_summary().is_dirty());

    let sd = ov.staging_dir().to_path_buf();
    let remaining: Vec<String> = std::fs::read_dir(&sd)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        remaining.is_empty(),
        "CoW fork must not leave orphan stage files after clean sync (found {remaining:?})"
    );
    drop(ov);
    assert!(
        !sd.exists(),
        "clean eject after CoW fork must remove now-empty staging_dir"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn mismatch_preserved_stage_file_is_never_overwritten_and_scoped_discard_protects_new_edits() {
    let root = std::env::temp_dir().join(format!("macudf-v042-mismatch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: true }, 30_000);
    let mut vol = UdfVolume::format_blank(dev, "MISMATCH_H").unwrap();
    vol.write_file("/existing.txt", b"v1".to_vec()).unwrap();

    // Session 1: stage a valuable file and crash
    let dev = {
        let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
        let f = ov.create(ROOT_INO, "valuable.doc").unwrap();
        ov.write(f.ino, 0, b"PRECIOUS UNBURNED DATA").unwrap();
        ov.into_volume().into_device()
    };

    // External modification advances VAT while preserving identical tree shape
    let mut v = UdfVolume::open(dev).unwrap();
    v.write_file("/existing.txt", b"v2 from windows".to_vec())
        .unwrap();

    // Session 2: mismatch preserves old staged file; creating a new file MUST NOT overwrite it!
    let mut ov2 = OverlayFs::open_persistent(v, &root).unwrap();
    assert!(ov2.journal_mismatch());
    assert_eq!(ov2.preserved_staging_count(), 1);

    let g = ov2.create(ROOT_INO, "new.txt").unwrap();
    ov2.write(g.ino, 0, b"new session data").unwrap();

    let sd = ov2.staging_dir().to_path_buf();
    let precious_intact = std::fs::read_dir(&sd)
        .unwrap()
        .flatten()
        .any(|e| std::fs::read(e.path()).map(|d| d == b"PRECIOUS UNBURNED DATA").unwrap_or(false));
    assert!(
        precious_intact,
        "preserved staged file must never be overwritten by a new session's staging file"
    );

    // Scoped `discard_preserved_archives` removes ONLY the old mismatch archive, leaving `new.txt` intact!
    ov2.discard_preserved_archives().unwrap();
    assert!(!ov2.journal_mismatch());
    assert_eq!(ov2.preserved_staging_count(), 0);
    assert_eq!(ov2.read(g.ino, 0, 100).unwrap(), b"new session data");

    ov2.sync_to_disc().unwrap();
    let mut cold = UdfVolume::open(ov2.into_volume().into_device()).unwrap();
    assert_eq!(cold.read_file("/new.txt").unwrap(), b"new session data");
    assert_eq!(cold.read_file("/existing.txt").unwrap(), b"v2 from windows");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn recovery_confirm_blocks_even_after_new_write_and_discard_refuses_when_session_mutated() {
    let root = std::env::temp_dir().join(format!("macudf-v042-confirm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 16_384);
    let vol = UdfVolume::format_blank(dev, "CONFIRM_BARRIER").unwrap();

    let dev = {
        let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
        let f = ov.create(ROOT_INO, "recovered.txt").unwrap();
        ov.write(f.ino, 0, b"from crash").unwrap();
        ov.into_volume().into_device()
    };

    let mut ov2 = OverlayFs::open_persistent(UdfVolume::open(dev).unwrap(), &root).unwrap();
    assert!(ov2.is_awaiting_recovery_confirm());

    // Writing a brand new file in this session MUST NOT lift the recovery confirmation barrier!
    let n = ov2.create(ROOT_INO, "brand_new.txt").unwrap();
    ov2.write(n.ino, 0, b"brand new").unwrap();
    assert!(ov2.is_awaiting_recovery_confirm());
    assert!(matches!(ov2.sync_to_disc(), Err(VfsError::InvalidInput(_))));

    // And `discard_pending_and_preserved` MUST refuse so `brand_new.txt` cannot be accidentally wiped!
    assert!(matches!(
        ov2.discard_pending_and_preserved(),
        Err(VfsError::InvalidInput(_))
    ));

    // Once confirmed, sync commits both cleanly
    ov2.confirm_recovered_pending();
    ov2.sync_to_disc().unwrap();
    let mut cold = UdfVolume::open(ov2.into_volume().into_device()).unwrap();
    assert_eq!(cold.read_file("/recovered.txt").unwrap(), b"from crash");
    assert_eq!(cold.read_file("/brand_new.txt").unwrap(), b"brand new");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cow_fork_preserves_old_stage_file_when_journal_write_fails_and_cleans_up_after_flush() {
    let root = std::env::temp_dir().join(format!(
        "macudf-v042-cow-journal-fail-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 20_000);
    let vol = UdfVolume::format_blank(dev, "COW_FAIL").unwrap();

    let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
    let sd = ov.staging_dir().to_path_buf();
    let f = ov.create(ROOT_INO, "doc.bin").unwrap();
    ov.write(f.ino, 0, b"v1-original").unwrap();
    ov.flush_journal_if_dirty();

    // Find the stage file currently referenced by on-disk `pending_manifest.tsv`
    let manifest_before = std::fs::read_to_string(sd.join("pending_manifest.tsv")).unwrap();
    let old_stage_name = manifest_before
        .lines()
        .find_map(|l| {
            let p: Vec<&str> = l.split('\t').collect();
            if p.len() >= 8 && p[0] == "N" && p[6] == "doc.bin" {
                Some(p[7].to_string())
            } else {
                None
            }
        })
        .expect("old stage filename in manifest");
    let old_stage_path = sd.join(&old_stage_name);
    assert!(old_stage_path.is_file());

    // Phase 1 freezes `doc.bin` for background burn
    let prepared = ov.prepare_sync().unwrap().expect("prepared sync");

    // Force `persist_journal()` to fail by occupying `pending_manifest.tmp` with a directory
    let blocker_dir = sd.join("pending_manifest.tmp");
    std::fs::create_dir(&blocker_dir).unwrap();

    // Concurrent write triggers CoW fork while `persist_journal()` fails
    ov.write(f.ino, 0, b"v2-after-fork").unwrap();

    // CRITICAL: old stage file referenced by on-disk manifest MUST NOT be deleted!
    assert!(
        old_stage_path.is_file(),
        "old stage file referenced by on-disk journal was deleted despite persist_journal() failure!"
    );

    // Unblock `pending_manifest.tmp` and flush journal -> old deferred stage file is now cleaned up!
    std::fs::remove_dir(&blocker_dir).unwrap();
    ov.flush_journal_if_dirty();
    assert!(
        !old_stage_path.exists(),
        "deferred superseded stage file should be cleaned up once journal persists successfully"
    );

    // Complete Phase 2 + Phase 3 + second sync -> zero orphan stage files remain
    let completed = prepared.execute();
    ov.finish_sync(completed).unwrap();
    ov.sync_to_disc().unwrap();

    let stage_left: Vec<String> = std::fs::read_dir(&sd)
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("stage_") && n.ends_with(".bin"))
        .collect();
    assert!(stage_left.is_empty(), "orphan stage files left: {stage_left:?}");

    let mut cold = UdfVolume::open(ov.into_volume().into_device()).unwrap();
    assert_eq!(cold.read_file("/doc.bin").unwrap(), b"v2-after-fork");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn lock_free_export_skips_dangling_symlinks_and_missing_sources_without_aborting() {
    use macudf_vfs::execute_staging_export;
    use std::os::unix::fs::symlink;

    let root = std::env::temp_dir().join(format!(
        "macudf-v042-export-resilient-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let src_dir = root.join("src");
    let dst_dir = root.join("dst");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::create_dir_all(&dst_dir).unwrap();

    let s1 = src_dir.join("stage_1.bin");
    let s2 = src_dir.join("stage_2.bin");
    let s_missing = src_dir.join("stage_gone.bin");
    std::fs::write(&s1, b"first file payload").unwrap();
    std::fs::write(&s2, b"second file payload").unwrap();

    // Plant a dangling symlink at `dst/hello.txt` (exists() == false, lstat == Ok!)
    let dangling = dst_dir.join("hello.txt");
    symlink("/nonexistent/macudf/target", &dangling).unwrap();
    assert!(!dangling.exists());
    assert!(std::fs::symlink_metadata(&dangling).is_ok());

    let plan = vec![
        (s1, vec!["hello.txt".to_string()]),
        (s_missing, vec!["vanished.txt".to_string()]),
        (s2, vec!["nested".to_string(), "ok.txt".to_string()]),
    ];

    let report = execute_staging_export(&plan, &dst_dir).unwrap();
    assert_eq!(report.exported, 2);
    // Missing source file (concurrently synced & removed) is classified as `skipped`, NOT `failed`!
    assert_eq!(report.skipped, 1);
    assert_eq!(report.failed, 0);
    assert!(report.errors.is_empty());

    // Dangling symlink must remain untouched; exported file lands at `hello_2.txt`!
    assert!(std::fs::symlink_metadata(&dangling)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read(dst_dir.join("hello_2.txt")).unwrap(),
        b"first file payload"
    );
    assert_eq!(
        std::fs::read(dst_dir.join("nested/ok.txt")).unwrap(),
        b"second file payload"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn discard_recovered_staging_preserves_committed_inode_numbers() {
    let root = std::env::temp_dir().join(format!(
        "macudf-v042-discard-ino-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 20_000);
    let mut vol = UdfVolume::format_blank(dev, "KEEP_INOS").unwrap();
    vol.mkdir("/docs").unwrap();
    vol.write_file("/docs/report.txt", b"committed report".to_vec())
        .unwrap();
    vol.write_file("/readme.txt", b"committed readme".to_vec())
        .unwrap();

    // Session 1: stage a new file and crash
    let dev = {
        let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
        let tmp = ov.create(ROOT_INO, "uncommitted.txt").unwrap();
        ov.write(tmp.ino, 0, b"staged only").unwrap();
        ov.into_volume().into_device()
    };

    // Session 2: record exact inodes of all committed nodes before discarding recovery
    let mut ov2 = OverlayFs::open_persistent(UdfVolume::open(dev).unwrap(), &root).unwrap();
    assert_eq!(ov2.recovered_pending_count(), 1);
    let docs_ino = ov2.lookup(ROOT_INO, "docs").unwrap().ino;
    let report_ino = ov2.lookup(docs_ino, "report.txt").unwrap().ino;
    let readme_ino = ov2.lookup(ROOT_INO, "readme.txt").unwrap().ino;
    assert!(ov2.lookup(ROOT_INO, "uncommitted.txt").is_ok());

    // Discard recovered pending changes
    ov2.discard_pending_and_preserved().unwrap();
    assert_eq!(ov2.recovered_pending_count(), 0);
    assert!(ov2.lookup(ROOT_INO, "uncommitted.txt").is_err());

    // Committed files and directories MUST retain their exact original inode numbers!
    assert_eq!(ov2.lookup(ROOT_INO, "docs").unwrap().ino, docs_ino);
    assert_eq!(ov2.lookup(docs_ino, "report.txt").unwrap().ino, report_ino);
    assert_eq!(ov2.lookup(ROOT_INO, "readme.txt").unwrap().ino, readme_ino);
    assert_eq!(ov2.read(report_ino, 0, 100).unwrap(), b"committed report");
    assert_eq!(ov2.read(readme_ino, 0, 100).unwrap(), b"committed readme");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn poisoned_overlay_drop_never_overwrites_main_manifest_and_writes_separate_dump() {
    let root = std::env::temp_dir().join(format!(
        "macudf-v042-poisoned-drop-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let dev = MockOpticalDevice::new_memory(MockMediaKind::CdR { linking_gap: false }, 20_000);
    let vol = UdfVolume::format_blank(dev, "POISON_SAFE").unwrap();

    let (dev, sd, original_manifest) = {
        let mut ov = OverlayFs::open_persistent(vol, &root).unwrap();
        let sd = ov.staging_dir().to_path_buf();
        let f = ov.create(ROOT_INO, "clean.txt").unwrap();
        ov.write(f.ino, 0, b"known good payload").unwrap();
        ov.flush_journal_if_dirty();
        let original_manifest = std::fs::read(sd.join("pending_manifest.tsv")).unwrap();

        // Simulate a half-mutated in-memory state right before a panic poisoned the mutex,
        // followed by daemon recovery calling `mark_poisoned()`, `set_draining(true)`, and `Drop`!
        let bad = ov.create(ROOT_INO, "half_mutated.tmp").unwrap();
        ov.write(bad.ino, 0, b"partial").unwrap();
        ov.mark_poisoned();
        ov.set_draining(true);
        let dev = ov.into_volume().into_device();
        // `ov` drops right here while `poisoned == true`!
        (dev, sd, original_manifest)
    };

    // 1. Main `pending_manifest.tsv` MUST remain byte-for-byte identical to the last known-good snapshot!
    assert_eq!(
        std::fs::read(sd.join("pending_manifest.tsv")).unwrap(),
        original_manifest,
        "poisoned Drop / set_draining MUST NOT overwrite main pending_manifest.tsv!"
    );

    // 2. A separate `pending_manifest.poisoned.*.tsv` dump MUST exist alongside it
    let poisoned_dumps: Vec<String> = std::fs::read_dir(&sd)
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("pending_manifest.poisoned.") && n.ends_with(".tsv"))
        .collect();
    assert!(
        !poisoned_dumps.is_empty(),
        "expected separate pending_manifest.poisoned.*.tsv dump in staging_dir"
    );

    // 3. Reopening the disc recovers `clean.txt` cleanly from the untouched main manifest
    //    AND surfaces ONLY the unreferenced poisoned-dump file (`half_mutated.tmp`) as
    //    `preserved_staging_count == 1` (never double-counting the live recovered `clean.txt`)!
    let mut ov2 = OverlayFs::open_persistent(UdfVolume::open(dev).unwrap(), &root).unwrap();
    let clean = ov2.lookup(ROOT_INO, "clean.txt").unwrap();
    assert_eq!(ov2.read(clean.ino, 0, 100).unwrap(), b"known good payload");
    assert!(ov2.lookup(ROOT_INO, "half_mutated.tmp").is_err());
    assert_eq!(ov2.recovered_pending_count(), 1);
    assert_eq!(
        ov2.preserved_staging_count(),
        1,
        "preserved_staging_count must exclude live recovered stage files"
    );

    // 4. Scoped `discard_preserved_archives` cleans up the poisoned dump without harming `clean.txt`
    ov2.discard_preserved_archives().unwrap();
    assert_eq!(ov2.read(clean.ino, 0, 100).unwrap(), b"known good payload");
    let dumps_left = std::fs::read_dir(&sd)
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .any(|n| n.starts_with("pending_manifest.poisoned."));
    assert!(!dumps_left, "discard_preserved_archives should clean poisoned manifest dumps");

    let _ = std::fs::remove_dir_all(&root);
}
