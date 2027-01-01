use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::cdb::{self, DataDirection};
use crate::error::{MmcError, Result, SenseData};
use crate::types::{
    CloseFunction, DiscInfo, DriveConfiguration, InquiryData, MediaProfile, SECTOR_SIZE, TrackInfo,
    WriteParameters,
};

/// Shared thread-safe progress tracker for optical burning, formatting, and session closing.
#[derive(Debug, Default)]
pub struct BurnProgress {
    phase: Mutex<String>,
    bytes_done: AtomicU64,
    bytes_total: AtomicU64,
}

impl BurnProgress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn begin(&self, phase: impl Into<String>, total_bytes: u64) {
        if let Ok(mut g) = self.phase.lock() {
            *g = phase.into();
        }
        self.bytes_done.store(0, Ordering::Relaxed);
        self.bytes_total.store(total_bytes, Ordering::Relaxed);
    }

    pub fn set_phase(&self, phase: impl Into<String>) {
        if let Ok(mut g) = self.phase.lock() {
            *g = phase.into();
        }
    }

    pub fn add_done(&self, delta: u64) {
        self.bytes_done.fetch_add(delta, Ordering::Relaxed);
    }

    pub fn clear(&self) {
        if let Ok(mut g) = self.phase.lock() {
            g.clear();
        }
        self.bytes_done.store(0, Ordering::Relaxed);
        self.bytes_total.store(0, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> (String, u64, u64) {
        let phase = self.phase.lock().map(|g| g.clone()).unwrap_or_default();
        (
            phase,
            self.bytes_done.load(Ordering::Relaxed),
            self.bytes_total.load(Ordering::Relaxed),
        )
    }
}

/// Max sectors per single SCSI READ(10)/WRITE(10) transfer (32 * 2048 = 64 KiB, safe for USB bridges).
pub const MAX_TRANSFER_SECTORS: usize = 32;

#[derive(Debug, Clone)]
pub struct ScsiResponse {
    pub scsi_status: u8,
    pub service_response: u8,
    pub transferred: u64,
    pub sense: Option<SenseData>,
}

/// Raw SCSI CDB pass-through transport.
pub trait ScsiTransport {
    fn execute_cdb(
        &mut self,
        cdb: &[u8],
        data: &mut [u8],
        direction: DataDirection,
        timeout_ms: u32,
    ) -> Result<ScsiResponse>;
}

/// High-level MMC optical drive abstraction (implemented by both real hardware and `MockOpticalDevice`).
pub trait OpticalDevice {
    fn inquiry(&mut self) -> Result<InquiryData>;
    fn test_unit_ready(&mut self) -> Result<()>;
    fn get_configuration(&mut self) -> Result<DriveConfiguration>;
    fn read_disc_info(&mut self) -> Result<DiscInfo>;
    fn read_track_info(&mut self, track_number: u32) -> Result<TrackInfo>;
    fn read_capacity(&mut self) -> Result<(u32, u32)>;
    fn read_write_params(&mut self) -> Result<WriteParameters>;
    fn set_write_params_incremental(&mut self, media: MediaProfile) -> Result<()>;
    fn read_sectors(&mut self, lba: u32, count: u16, buf: &mut [u8]) -> Result<()>;
    fn write_sectors(&mut self, lba: u32, data: &[u8]) -> Result<()>;
    fn synchronize_cache(&mut self) -> Result<()>;
    fn close_track_or_session(&mut self, func: CloseFunction, track_num: u16) -> Result<()>;
    fn prevent_medium_removal(&mut self, prevent: bool) -> Result<()>;
    fn eject(&mut self) -> Result<()>;

    /// Attach an optional live progress tracker updated on every 64 KiB write chunk.
    fn set_progress(&mut self, _progress: Option<Arc<BurnProgress>>) {}
    fn progress(&self) -> Option<Arc<BurnProgress>> {
        None
    }

    /// Convenience: read a single 2048-byte sector.
    fn read_sector(&mut self, lba: u32) -> Result<[u8; SECTOR_SIZE]> {
        let mut buf = [0u8; SECTOR_SIZE];
        self.read_sectors(lba, 1, &mut buf)?;
        Ok(buf)
    }

    /// Convenience: return the active (last) track's TrackInfo.
    fn active_track_info(&mut self) -> Result<TrackInfo> {
        let di = self.read_disc_info()?;
        let track_num = di.last_track_in_last_session.max(1) as u32;
        self.read_track_info(track_num)
    }
}

/// Wraps any `ScsiTransport` (e.g., macOS IOKit `SCSITaskLib`) as an `OpticalDevice`.
pub struct MmcDrive<T: ScsiTransport> {
    transport: T,
    progress: Option<Arc<BurnProgress>>,
}

impl<T: ScsiTransport> MmcDrive<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            progress: None,
        }
    }

    pub fn into_inner(self) -> T {
        self.transport
    }

    /// Execute a command, automatically retrying transient UNIT ATTENTION or BECOMING READY responses.
    fn exec_checked(
        &mut self,
        op: &'static str,
        cdb: &[u8],
        data: &mut [u8],
        direction: DataDirection,
        timeout_ms: u32,
        max_retries: usize,
    ) -> Result<ScsiResponse> {
        let mut attempt = 0usize;
        loop {
            let resp = self.transport.execute_cdb(cdb, data, direction, timeout_ms)?;
            if resp.scsi_status == 0x00 {
                return Ok(resp);
            }
            let retryable = resp.sense.as_ref().is_some_and(|s| {
                s.is_unit_attention() || s.is_becoming_ready()
            });
            if retryable && attempt < max_retries {
                attempt += 1;
                let delay = if resp.sense.as_ref().is_some_and(|s| s.is_becoming_ready()) {
                    Duration::from_millis(500)
                } else {
                    Duration::from_millis(50)
                };
                thread::sleep(delay);
                continue;
            }
            return Err(MmcError::ScsiCheckCondition {
                op,
                status: resp.scsi_status,
                sense: resp.sense,
            });
        }
    }

    /// Poll TEST UNIT READY until long operations (SYNCHRONIZE CACHE / CLOSE SESSION) finish.
    fn wait_ready(&mut self, timeout_secs: u64) -> Result<()> {
        let max_iters = timeout_secs * 4;
        for _ in 0..max_iters {
            // Lead-out / cache flush can take minutes without any WRITE: keep the Mac awake.
            crate::power::note_write_activity();
            let cdb = cdb::cdb_test_unit_ready();
            let resp = self
                .transport
                .execute_cdb(&cdb, &mut [], DataDirection::None, 10_000)?;
            if resp.scsi_status == 0x00 {
                return Ok(());
            }
            if let Some(sense) = &resp.sense {
                if sense.is_becoming_ready() || sense.is_unit_attention() {
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
            }
            return Err(MmcError::ScsiCheckCondition {
                op: "TEST UNIT READY (wait)",
                status: resp.scsi_status,
                sense: resp.sense,
            });
        }
        Err(MmcError::Transport {
            code: -1,
            message: "Timed out waiting for optical drive to become ready".into(),
        })
    }
}

impl<T: ScsiTransport> OpticalDevice for MmcDrive<T> {
    fn inquiry(&mut self) -> Result<InquiryData> {
        let mut buf = vec![0u8; 96];
        let cdb = cdb::cdb_inquiry(buf.len() as u8);
        self.exec_checked("INQUIRY", &cdb, &mut buf, DataDirection::Read, 10_000, 3)?;
        cdb::parse_inquiry(&buf)
    }

    fn test_unit_ready(&mut self) -> Result<()> {
        let cdb = cdb::cdb_test_unit_ready();
        self.exec_checked("TEST UNIT READY", &cdb, &mut [], DataDirection::None, 10_000, 5)?;
        Ok(())
    }

    fn get_configuration(&mut self) -> Result<DriveConfiguration> {
        let mut buf = vec![0u8; 4096];
        let cdb = cdb::cdb_get_configuration(0, 0, buf.len() as u16);
        self.exec_checked(
            "GET CONFIGURATION",
            &cdb,
            &mut buf,
            DataDirection::Read,
            10_000,
            3,
        )?;
        cdb::parse_get_configuration(&buf)
    }

    fn read_disc_info(&mut self) -> Result<DiscInfo> {
        let mut buf = vec![0u8; 64];
        let cdb = cdb::cdb_read_disc_information(buf.len() as u16);
        self.exec_checked(
            "READ DISC INFORMATION",
            &cdb,
            &mut buf,
            DataDirection::Read,
            15_000,
            5,
        )?;
        cdb::parse_disc_info(&buf)
    }

    fn read_track_info(&mut self, track_number: u32) -> Result<TrackInfo> {
        let mut buf = vec![0u8; 48];
        let cdb = cdb::cdb_read_track_information(track_number, buf.len() as u16);
        self.exec_checked(
            "READ TRACK INFORMATION",
            &cdb,
            &mut buf,
            DataDirection::Read,
            15_000,
            5,
        )?;
        cdb::parse_track_info(&buf)
    }

    fn read_capacity(&mut self) -> Result<(u32, u32)> {
        let mut buf = vec![0u8; 8];
        let cdb = cdb::cdb_read_capacity_10();
        self.exec_checked("READ CAPACITY(10)", &cdb, &mut buf, DataDirection::Read, 10_000, 3)?;
        cdb::parse_read_capacity_10(&buf)
    }

    fn read_write_params(&mut self) -> Result<WriteParameters> {
        let mut buf = vec![0u8; 128];
        let cdb = cdb::cdb_mode_sense_10(0x05, buf.len() as u16);
        self.exec_checked(
            "MODE SENSE(10) Page 0x05",
            &cdb,
            &mut buf,
            DataDirection::Read,
            10_000,
            3,
        )?;
        cdb::parse_write_parameters_mode_sense(&buf)
    }

    fn set_write_params_incremental(&mut self, media: MediaProfile) -> Result<()> {
        let current = self.read_write_params()?;
        let mut payload = cdb::build_incremental_write_params_payload(&current, media);
        let cdb = cdb::cdb_mode_select_10(payload.len() as u16);
        match self.exec_checked(
            "MODE SELECT(10) Page 0x05",
            &cdb,
            &mut payload,
            DataDirection::Write,
            15_000,
            3,
        ) {
            Ok(_) => Ok(()),
            Err(MmcError::ScsiCheckCondition {
                sense: Some(ref s), ..
            }) if s.is_invalid_param_list() => {
                // Fallback for legacy drives that reject BUFE or LS_V optional bits
                let mut fallback =
                    cdb::build_incremental_write_params_payload_opts(&current, media, false, false);
                let cdb_fb = cdb::cdb_mode_select_10(fallback.len() as u16);
                self.exec_checked(
                    "MODE SELECT(10) Page 0x05 (fallback)",
                    &cdb_fb,
                    &mut fallback,
                    DataDirection::Write,
                    15_000,
                    3,
                )?;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn read_sectors(&mut self, lba: u32, count: u16, buf: &mut [u8]) -> Result<()> {
        let needed = (count as usize) * SECTOR_SIZE;
        if buf.len() < needed {
            return Err(MmcError::InvalidArgument(format!(
                "read buffer too small: {} < {}",
                buf.len(),
                needed
            )));
        }
        let mut offset = 0usize;
        let mut cur_lba = lba;
        let mut remaining = count as usize;
        while remaining > 0 {
            let chunk = remaining.min(MAX_TRANSFER_SECTORS);
            let byte_len = chunk * SECTOR_SIZE;
            let cdb = cdb::cdb_read_10(cur_lba, chunk as u16);
            self.exec_checked(
                "READ(10)",
                &cdb,
                &mut buf[offset..offset + byte_len],
                DataDirection::Read,
                30_000,
                3,
            )?;
            offset += byte_len;
            cur_lba += chunk as u32;
            remaining -= chunk;
        }
        Ok(())
    }

    fn write_sectors(&mut self, lba: u32, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        crate::power::note_write_activity();
        if data.len() % SECTOR_SIZE != 0 {
            return Err(MmcError::InvalidArgument(format!(
                "write data length {} is not a multiple of sector size {}",
                data.len(),
                SECTOR_SIZE
            )));
        }
        let total_sectors = data.len() / SECTOR_SIZE;
        let mut offset = 0usize;
        let mut cur_lba = lba;
        let mut remaining = total_sectors;
        while remaining > 0 {
            let chunk = remaining.min(MAX_TRANSFER_SECTORS);
            let byte_len = chunk * SECTOR_SIZE;
            let mut slice = data[offset..offset + byte_len].to_vec();
            let cdb = cdb::cdb_write_10(cur_lba, chunk as u16);
            self.exec_checked(
                "WRITE(10)",
                &cdb,
                &mut slice,
                DataDirection::Write,
                60_000,
                60,
            )?;
            if let Some(ref p) = self.progress {
                p.add_done(byte_len as u64);
            }
            offset += byte_len;
            cur_lba += chunk as u32;
            remaining -= chunk;
        }
        Ok(())
    }

    fn synchronize_cache(&mut self) -> Result<()> {
        crate::power::note_write_activity();
        // Use IMMED=1 + TEST UNIT READY polling to prevent USB-SATA bridge 30s bulk timeouts;
        // fall back to synchronous IMMED=0 only if a drive rejects IMMED=1.
        let cdb_immed = cdb::cdb_synchronize_cache(true);
        match self.exec_checked(
            "SYNCHRONIZE CACHE",
            &cdb_immed,
            &mut [],
            DataDirection::None,
            30_000,
            3,
        ) {
            Ok(_) => self.wait_ready(180),
            Err(MmcError::ScsiCheckCondition {
                sense: Some(ref s), ..
            }) if s.is_invalid_cdb_field() => {
                let cdb_sync = cdb::cdb_synchronize_cache(false);
                self.exec_checked(
                    "SYNCHRONIZE CACHE",
                    &cdb_sync,
                    &mut [],
                    DataDirection::None,
                    180_000,
                    3,
                )?;
                self.wait_ready(120)
            }
            Err(e) => Err(e),
        }
    }

    fn close_track_or_session(&mut self, func: CloseFunction, track_num: u16) -> Result<()> {
        crate::power::note_write_activity();
        // Use IMMED=1 + TEST UNIT READY polling to prevent USB-SATA bridge resets during 20-60s lead-out burns.
        let cdb_immed = cdb::cdb_close_track_session(func, track_num, true);
        match self.exec_checked(
            "CLOSE TRACK/SESSION",
            &cdb_immed,
            &mut [],
            DataDirection::None,
            30_000,
            3,
        ) {
            Ok(_) => self.wait_ready(300),
            Err(MmcError::ScsiCheckCondition {
                sense: Some(ref s), ..
            }) if s.is_invalid_cdb_field() => {
                let cdb_sync = cdb::cdb_close_track_session(func, track_num, false);
                self.exec_checked(
                    "CLOSE TRACK/SESSION",
                    &cdb_sync,
                    &mut [],
                    DataDirection::None,
                    300_000,
                    3,
                )?;
                self.wait_ready(240)
            }
            Err(e) => Err(e),
        }
    }

    fn prevent_medium_removal(&mut self, prevent: bool) -> Result<()> {
        let cdb = cdb::cdb_prevent_allow_medium_removal(prevent);
        self.exec_checked(
            "PREVENT ALLOW MEDIUM REMOVAL",
            &cdb,
            &mut [],
            DataDirection::None,
            10_000,
            3,
        )?;
        Ok(())
    }

    fn eject(&mut self) -> Result<()> {
        let _ = self.prevent_medium_removal(false);
        let cdb = cdb::cdb_start_stop_unit(true, false);
        self.exec_checked("START STOP UNIT (eject)", &cdb, &mut [], DataDirection::None, 20_000, 2)?;
        Ok(())
    }

    fn set_progress(&mut self, progress: Option<Arc<BurnProgress>>) {
        self.progress = progress;
    }

    fn progress(&self) -> Option<Arc<BurnProgress>> {
        self.progress.clone()
    }
}
