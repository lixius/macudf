mod daemon;

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use macudf_mmc::{
    CDR_700M_SECTORS, DVDR_4G7_SECTORS, MockMediaKind, MockOpticalDevice, OpticalDevice,
    SECTOR_SIZE,
};
use macudf_mount::{MountBackendChoice, MountedVolume};
use macudf_udf::{StagedOp, UdfVolume};
use macudf_vfs::OverlayFs;

#[cfg(target_os = "macos")]
use macudf_mmc::{MacOpticalTransport, list_drives, list_drives_detailed};

static STOP_MOUNT: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigint(_sig: i32) {
    STOP_MOUNT.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    unsafe {
        signal(2, handle_sigint);  // SIGINT
        signal(15, handle_sigint); // SIGTERM
    }
}

enum Target {
    Image {
        path: PathBuf,
        kind: MockMediaKind,
        sectors: u32,
    },
    Drive {
        index: usize,
        unmount: bool,
    },
}

fn usage() {
    eprintln!(
        r#"macudf - Modern macOS UDF 2.01 (Live File System / VAT) tool for CD-R & DVD-R

USAGE:
  macudf probe [--no-unmount]
      Detect connected macOS optical drives and query MMC status, media profile,
      disc status, track NWA / LRA, free blocks, and Write Parameters Page 0x05.

  macudf [TARGET] format <LABEL> [--size-mb <MB>]
      Format a blank CD-R/DVD-R (or new mock image) as UDF 2.01 + VAT.

  macudf [TARGET] info
      Show UDF volume metadata, VAT status, NWA, and remaining disc space.

  macudf [TARGET] ls [PATH] [--all]
      List files and directories on disc (--all also shows deleted markers).

  macudf [TARGET] cat <DISC_PATH>
      Print file contents from disc to stdout.

  macudf [TARGET] get <DISC_PATH> <LOCAL_DEST>
      Copy a file out of the disc to a local path.

  macudf [TARGET] put <LOCAL_SRC> <DISC_PATH>
      Append/overwrite a file on disc (single VAT commit).

  macudf [TARGET] mkdir <DISC_PATH>
      Create a directory on disc (single VAT commit).

  macudf [TARGET] rm <DISC_PATH>
      Mark a file or empty directory as deleted (FID Deleted flag + new VAT).

  macudf [TARGET] close [--finalize]
      Close the current session (or finalize the disc) for legacy player compatibility.

  macudf [TARGET] mount <MOUNTPOINT> [--backend auto|macfuse|nfs] [--auto-sync <SECS>] [--close-on-exit]
      Mount the disc in Finder like a USB flash drive (macFUSE 5 FSKit with automatic
      zero-dependency embedded NFSv3 fallback). Press Ctrl+C to flush staged writes and unmount.

  macudf daemon [--socket <PATH>] [--mount-root <DIR>]
      Run background control daemon for the SwiftUI menu bar app (default socket: ~/Library/Caches/MacUDF/daemon.sock).

TARGET OPTIONS:
  --drive <INDEX>      Target physical optical drive by index from `macudf probe` (default: 0)
  --no-unmount         Do not auto-unmount macOS volume before opening physical drive
  --image <PATH>       Use a mock CD-R/DVD-R image file instead of physical hardware
  --media <cdr|dvdr>   Simulated media type for --image (default: dvdr)
  --linking-gap        Simulate real CD-R 7-sector linking gap on --image --media cdr
  --no-ecc-pad         Disable 16-sector ECC padding on --image --media dvdr
"#
    );
}

fn fmt_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn run_probe(unmount: bool) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = unmount;
        return Err("probe is only supported on macOS".into());
    }

    #[cfg(target_os = "macos")]
    {
        let drives = list_drives_detailed()?;
        if drives.is_empty() {
            println!("No optical drives found (IOSCSIMultimediaCommandsDevice).");
            println!("Plug in a USB CD/DVD drive and re-run `macudf probe`.");
            return Ok(());
        }

        println!("Found {} optical drive(s):\n", drives.len());
        for (idx, d) in drives.iter().enumerate() {
            println!(
                "[Drive #{idx}] {} {} (rev {})  entry_id=0x{:x}",
                d.vendor, d.product, d.revision, d.registry_entry_id
            );
            println!(
                "  BSD node: {} | has_media={} | mounted={} | exclusive_avail={}",
                d.bsd_name.as_deref().unwrap_or("(none)"),
                d.has_media,
                d.is_mounted,
                d.exclusive_available
            );

            match MacOpticalTransport::open_drive(d.registry_entry_id, unmount) {
                Ok(mut drv) => {
                    match drv.inquiry() {
                        Ok(inq) => println!(
                            "  SCSI INQUIRY: type=0x{:02X} removable={} vendor={:?} product={:?} rev={:?}",
                            inq.peripheral_device_type,
                            inq.removable,
                            inq.vendor,
                            inq.product,
                            inq.revision
                        ),
                        Err(e) => println!("  SCSI INQUIRY error: {e}"),
                    }

                    match drv.get_configuration() {
                        Ok(cfg) => {
                            println!("  Current Profile: {}", cfg.current_profile);
                            println!(
                                "  Incremental Streaming Writable: {}",
                                cfg.supports_incremental_streaming
                            );
                            let profs: Vec<String> = cfg
                                .supported_profiles
                                .iter()
                                .map(|p| format!("{p}"))
                                .collect();
                            println!("  Supported Profiles: {}", profs.join(", "));
                        }
                        Err(e) => println!("  GET CONFIGURATION error: {e}"),
                    }

                    match drv.test_unit_ready() {
                        Ok(()) => {
                            println!("  Unit Status: READY (media inserted)");
                            if let Ok(di) = drv.read_disc_info() {
                                println!(
                                    "  Disc Info: status={} | last_session={} | erasable={} | sessions={} | tracks={}..{}",
                                    di.disc_status,
                                    di.last_session_status,
                                    di.erasable,
                                    di.num_sessions,
                                    di.first_track_number,
                                    di.last_track_in_last_session
                                );
                                for t in di.first_track_number..=di.last_track_in_last_session {
                                    if let Ok(ti) = drv.read_track_info(t as u32) {
                                        println!(
                                            "  Track #{}: session={} blank={} packet={} fixed={} start={} size={} NWA={} (valid={}) LRA={} (valid={}) free={} ({})",
                                            ti.track_number,
                                            ti.session_number,
                                            ti.blank,
                                            ti.packet,
                                            ti.fixed_packet,
                                            ti.track_start_address,
                                            ti.track_size,
                                            ti.next_writable_address,
                                            ti.nwa_valid,
                                            ti.last_recorded_address,
                                            ti.lra_valid,
                                            ti.free_blocks,
                                            fmt_bytes(ti.free_blocks as u64 * SECTOR_SIZE as u64)
                                        );
                                    }
                                }
                            }
                            if let Ok(wp) = drv.read_write_params() {
                                println!(
                                    "  Write Params (Page 0x05): write_type=0x{:X} multi_session={} fixed_pkt={} track_mode=0x{:X} data_blk_type=0x{:X} link_size={} pkt_size={}",
                                    wp.write_type,
                                    wp.multi_session,
                                    wp.fixed_packet,
                                    wp.track_mode,
                                    wp.data_block_type,
                                    wp.link_size,
                                    wp.packet_size
                                );
                            }
                        }
                        Err(e) => println!("  Unit Status: NOT READY ({e})"),
                    }
                }
                Err(e) => {
                    println!("  Could not open exclusive SCSI access: {e}");
                }
            }
            println!();
        }
        Ok(())
    }
}

fn dispatch_with_device<D: OpticalDevice + Send + 'static>(
    device: D,
    cmd: &str,
    args: &[String],
    backend_choice: MountBackendChoice,
    auto_sync_secs: u64,
    close_on_exit: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    match cmd {
        "format" => {
            let label = args.first().map(|s| s.as_str()).unwrap_or("MACUDF_DISC");
            let mut vol = UdfVolume::format_blank(device, label)?;
            let info = vol.info()?;
            println!("Formatted UDF 2.01 + VAT volume {:?}", info.label);
            println!(
                "  Partition start: LBA {} | VAT ICB: LBA {:?} | NWA: {} | Free: {} sectors ({})",
                info.partition_start,
                info.vat_icb_lba,
                info.next_writable_address,
                info.free_blocks,
                fmt_bytes(info.free_blocks as u64 * SECTOR_SIZE as u64)
            );
        }
        "info" => {
            let mut vol = UdfVolume::open(device)?;
            let info = vol.info()?;
            println!("Volume Label:      {}", info.label);
            println!("UDF Revision:      0x{:04X}", info.udf_revision);
            println!("VAT Mode:          {}", info.is_vat);
            println!("Closed/Finalized:  {}", info.closed);
            println!(
                "Session Status:    {} (sessions={}, active_track={})",
                if info.closed {
                    "Finalized (Read-Only)"
                } else if info.session_open {
                    "Open (Unclosed)"
                } else {
                    "Closed & Appendable"
                },
                info.num_sessions,
                info.active_track
            );
            println!("Partition Start:   LBA {}", info.partition_start);
            println!("Partition Length:  {} sectors", info.partition_length);
            println!("Latest VAT ICB:    LBA {:?}", info.vat_icb_lba);
            println!("VAT Entries:       {}", info.vat_entries);
            println!("Files / Dirs:      {} / {}", info.num_files, info.num_dirs);
            println!("Next Writable LBA: {}", info.next_writable_address);
            println!(
                "Free Space:        {} sectors ({})",
                info.free_blocks,
                fmt_bytes(info.free_blocks as u64 * SECTOR_SIZE as u64)
            );
        }
        "ls" => {
            let mut include_deleted = false;
            let mut path = "/";
            for a in args {
                if a == "--all" || a == "-a" {
                    include_deleted = true;
                } else {
                    path = a.as_str();
                }
            }
            let mut vol = UdfVolume::open(device)?;
            let entries = vol.list_dir(path, include_deleted)?;
            for e in entries {
                let kind = if e.deleted {
                    "[DEL]"
                } else if e.is_dir {
                    "[DIR]"
                } else {
                    "     "
                };
                println!(
                    "{kind} {:>10}  {:04}-{:02}-{:02} {:02}:{:02}:{:02}  vLBN={:<4}  {}",
                    if e.is_dir { "-".into() } else { e.size.to_string() },
                    e.modify_time.year,
                    e.modify_time.month,
                    e.modify_time.day,
                    e.modify_time.hour,
                    e.modify_time.minute,
                    e.modify_time.second,
                    e.virtual_lbn,
                    e.name
                );
            }
        }
        "cat" => {
            let path = args.first().ok_or("missing <DISC_PATH>")?;
            let mut vol = UdfVolume::open(device)?;
            let data = vol.read_file(path)?;
            use std::io::Write;
            std::io::stdout().write_all(&data)?;
        }
        "get" => {
            if args.len() < 2 {
                return Err("usage: macudf ... get <DISC_PATH> <LOCAL_DEST>".into());
            }
            let mut vol = UdfVolume::open(device)?;
            let data = vol.read_file(&args[0])?;
            fs::write(&args[1], &data)?;
            println!("Copied {} ({}) -> {}", args[0], fmt_bytes(data.len() as u64), args[1]);
        }
        "put" => {
            if args.len() < 2 {
                return Err("usage: macudf ... put <LOCAL_SRC> <DISC_PATH>".into());
            }
            let data = fs::read(&args[0])?;
            let len = data.len();
            let mut vol = UdfVolume::open(device)?;
            vol.commit_batch(&[StagedOp::WriteFile {
                path: args[1].clone(),
                data,
            }])?;
            let info = vol.info()?;
            println!(
                "Committed {} ({}) -> {} | New VAT LBA {:?} | NWA {} | Free {}",
                args[0],
                fmt_bytes(len as u64),
                args[1],
                info.vat_icb_lba,
                info.next_writable_address,
                fmt_bytes(info.free_blocks as u64 * SECTOR_SIZE as u64)
            );
        }
        "mkdir" => {
            let path = args.first().ok_or("missing <DISC_PATH>")?;
            let mut vol = UdfVolume::open(device)?;
            vol.mkdir(path)?;
            let info = vol.info()?;
            println!(
                "Created directory {} | New VAT LBA {:?} | NWA {}",
                path, info.vat_icb_lba, info.next_writable_address
            );
        }
        "rm" => {
            let path = args.first().ok_or("missing <DISC_PATH>")?;
            let mut vol = UdfVolume::open(device)?;
            vol.delete(path)?;
            let info = vol.info()?;
            println!(
                "Marked deleted {} | New VAT LBA {:?} | NWA {}",
                path, info.vat_icb_lba, info.next_writable_address
            );
        }
        "close" => {
            let finalize = args.iter().any(|a| a == "--finalize");
            let mut vol = UdfVolume::open(device)?;
            vol.close_session(finalize)?;
            println!(
                "{} completed.",
                if finalize { "Finalize disc" } else { "Close session" }
            );
        }
        "mount" => {
            let mp = args
                .first()
                .map(PathBuf::from)
                .ok_or("usage: macudf [TARGET] mount <MOUNTPOINT>")?;
            let vol = UdfVolume::open(device)?;
            let overlay = OverlayFs::open(vol)?;
            let label = overlay.volume_info().label.clone();
            let fs_arc = Arc::new(Mutex::new(overlay));

            STOP_MOUNT.store(false, Ordering::SeqCst);
            install_signal_handlers();

            let mut mounted = MountedVolume::mount(Arc::clone(&fs_arc), &mp, &label, backend_choice)?;
            println!(
                "Mounted '{}' at {} via {}",
                label,
                mp.display(),
                mounted.backend()
            );
            if let Some(reason) = mounted.fallback_reason() {
                println!("  (Note: automatic fallback from macFUSE 5: {reason})");
            }
            if auto_sync_secs > 0 {
                println!(
                    "Auto-sync enabled: staged writes commit automatically after {auto_sync_secs}s idle. Press Ctrl+C to flush & unmount."
                );
            } else {
                println!("Auto-sync disabled: staged writes commit on unmount (Ctrl+C).");
            }

            while !STOP_MOUNT.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(500));
                if auto_sync_secs > 0 {
                    let mut g = fs_arc.lock().unwrap();
                    let pending = g.pending_summary();
                    if pending.is_dirty()
                        && pending
                            .last_write_age_secs
                            .is_some_and(|age| age >= auto_sync_secs)
                    {
                        match g.sync_to_disc() {
                            Ok(rep) if rep.ops_committed > 0 => {
                                println!(
                                    "[sync] Committed {} op(s), {} -> VAT LBA {:?}, NWA {}, free {}",
                                    rep.ops_committed,
                                    fmt_bytes(rep.bytes_written),
                                    rep.new_vat_lba,
                                    rep.new_nwa,
                                    fmt_bytes(rep.free_blocks as u64 * SECTOR_SIZE as u64)
                                );
                            }
                            Err(e) => eprintln!("[sync] Error: {e}"),
                            _ => {}
                        }
                    }
                }
            }

            println!("\nFlushing pending changes before unmounting {}...", mp.display());
            fs_arc.lock().unwrap().set_draining(true);
            let rep = match fs_arc.lock().unwrap().sync_to_disc() {
                Ok(r) => r,
                Err(e) => {
                    let staging = fs_arc.lock().unwrap().staging_dir().display().to_string();
                    let _ = mounted.unmount();
                    return Err(format!(
                        "Final sync failed ({e}); uncommitted staged files preserved at {staging}"
                    )
                    .into());
                }
            };
            let _ = mounted.unmount();
            fs_arc.lock().unwrap().finish_eject(close_on_exit, false, false)?;
            println!(
                "Done. Final sync: {} op(s), {}, VAT LBA {:?}, free {}",
                rep.ops_committed,
                fmt_bytes(rep.bytes_written),
                rep.new_vat_lba,
                fmt_bytes(rep.free_blocks as u64 * SECTOR_SIZE as u64)
            );
        }
        other => {
            return Err(format!("Unknown subcommand: {other}").into());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn current_uid() -> u32 {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    unsafe { getuid() }
}

#[cfg(not(unix))]
fn current_uid() -> u32 {
    0
}

fn default_socket_path() -> PathBuf {
    if let Ok(home) = env::var("HOME") {
        let candidate = PathBuf::from(home)
            .join("Library")
            .join("Caches")
            .join("MacUDF")
            .join("daemon.sock");
        // Keep well below macOS sockaddr_un.sun_path 104-byte limit
        if candidate.to_string_lossy().len() <= 96 {
            return candidate;
        }
    }
    PathBuf::from(format!("/tmp/macudf-{}.sock", current_uid()))
}

fn main() {
    if let Err(e) = run() {
        eprintln!("Error: {e}");
        process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    if raw_args.is_empty() || raw_args.iter().any(|a| a == "-h" || a == "--help") {
        usage();
        return Ok(());
    }

    let mut image_path: Option<PathBuf> = None;
    let mut media_str = String::from("dvdr");
    let mut linking_gap = false;
    let mut ecc_pad = true;
    let mut drive_index: usize = 0;
    let mut unmount = true;
    let mut size_mb: Option<u32> = None;
    let mut backend_choice = MountBackendChoice::Auto;
    let mut auto_sync_secs: u64 = 5;
    let mut close_on_exit = false;
    let mut socket_path = default_socket_path();
    let mut mount_root = env::var("HOME")
        .map(|h| PathBuf::from(h).join("MacUDF").join("Discs"))
        .unwrap_or_else(|_| PathBuf::from("/tmp/MacUDF"));
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "--image" => {
                i += 1;
                image_path = Some(PathBuf::from(raw_args.get(i).cloned().unwrap_or_default()));
            }
            "--media" => {
                i += 1;
                media_str = raw_args.get(i).cloned().unwrap_or_else(|| "dvdr".into());
            }
            "--linking-gap" => linking_gap = true,
            "--no-ecc-pad" => ecc_pad = false,
            "--drive" => {
                i += 1;
                drive_index = raw_args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
            }
            "--no-unmount" => unmount = false,
            "--size-mb" => {
                i += 1;
                size_mb = raw_args.get(i).and_then(|s| s.parse().ok());
            }
            "--backend" => {
                i += 1;
                backend_choice = match raw_args.get(i).map(|s| s.as_str()) {
                    Some("macfuse") | Some("fuse") | Some("fskit") => MountBackendChoice::MacFuse5Fskit,
                    Some("nfs") | Some("nfs3") => MountBackendChoice::BuiltinNfs3,
                    _ => MountBackendChoice::Auto,
                };
            }
            "--auto-sync" => {
                i += 1;
                auto_sync_secs = raw_args.get(i).and_then(|s| s.parse().ok()).unwrap_or(5);
            }
            "--no-auto-sync" => auto_sync_secs = 0,
            "--close-on-exit" => close_on_exit = true,
            "--socket" => {
                i += 1;
                if let Some(p) = raw_args.get(i) {
                    socket_path = PathBuf::from(p);
                }
            }
            "--mount-root" => {
                i += 1;
                if let Some(p) = raw_args.get(i) {
                    mount_root = PathBuf::from(p);
                }
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    if positional.is_empty() {
        usage();
        return Ok(());
    }

    let cmd = positional[0].as_str();
    let cmd_args = &positional[1..];

    if cmd == "probe" {
        return run_probe(unmount);
    }
    if cmd == "daemon" {
        return daemon::run_daemon(&socket_path, &mount_root);
    }

    let target = if let Some(path) = image_path {
        let kind = match media_str.to_lowercase().as_str() {
            "cdr" | "cd-r" => MockMediaKind::CdR { linking_gap },
            "dvdr" | "dvd-r" => MockMediaKind::DvdR { ecc_pad },
            other => {
                return Err(format!("unknown --media '{other}', expected 'cdr' or 'dvdr'").into());
            }
        };
        let sectors = match size_mb {
            Some(mb) => mb.saturating_mul(512), // 1 MiB = 512 * 2048B
            None => match kind {
                MockMediaKind::CdR { .. } => CDR_700M_SECTORS,
                MockMediaKind::DvdR { .. } => DVDR_4G7_SECTORS,
            },
        };
        Target::Image { path, kind, sectors }
    } else {
        Target::Drive {
            index: drive_index,
            unmount,
        }
    };

    match target {
        Target::Image { path, kind, sectors } => {
            let dev = if cmd == "format" {
                MockOpticalDevice::create_file(&path, kind, sectors)?
            } else {
                MockOpticalDevice::open_file(&path, kind, sectors)?
            };
            dispatch_with_device(dev, cmd, cmd_args, backend_choice, auto_sync_secs, close_on_exit)
        }
        Target::Drive { index, unmount } => {
            #[cfg(target_os = "macos")]
            {
                let drives = list_drives()?;
                let d = drives.get(index).ok_or_else(|| {
                    format!("Drive index {index} not found (found {} drives)", drives.len())
                })?;
                let drv = MacOpticalTransport::open_drive(d.registry_entry_id, unmount)?;
                dispatch_with_device(drv, cmd, cmd_args, backend_choice, auto_sync_secs, close_on_exit)
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (index, unmount);
                Err("Physical drive access is only implemented on macOS".into())
            }
        }
    }
}
