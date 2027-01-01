#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{CStr, CString};
    use std::os::raw::c_char;

    use crate::cdb::DataDirection;
    use crate::device::{MmcDrive, ScsiResponse, ScsiTransport};
    use crate::error::{MmcError, Result, SenseData};
    use crate::types::SystemDriveInfo;

    const MACUDF_SCSI_DIR_NONE: u8 = 0;
    const MACUDF_SCSI_DIR_READ: u8 = 1;
    const MACUDF_SCSI_DIR_WRITE: u8 = 2;

    #[repr(C)]
    struct MacOpticalDriveInfo {
        registry_entry_id: u64,
        vendor: [c_char; 64],
        product: [c_char; 64],
        revision: [c_char; 32],
        bsd_name: [c_char; 64],
        volume_kind: [c_char; 32],
        has_media: i32,
        is_mounted: i32,
        exclusive_available: i32,
    }

    #[repr(C)]
    struct MacScsiHandle {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct MacMountBlocker {
        _private: [u8; 0],
    }

    unsafe extern "C" {
        fn macudf_preclaim_set_enabled(enabled: i32);
        fn macudf_preclaim_arm(drive_entry_id: u64);
        fn macudf_preclaim_generation(drive_entry_id: u64) -> u64;
        fn macudf_list_drives(
            out_drives: *mut MacOpticalDriveInfo,
            max_count: usize,
            check_exclusive: i32,
        ) -> i32;
        fn macudf_open_drive(
            registry_entry_id: u64,
            unmount_first: i32,
            io_return_out: *mut i32,
            err_msg: *mut c_char,
            err_msg_len: usize,
        ) -> *mut MacScsiHandle;
        fn macudf_exec_cdb(
            handle: *mut MacScsiHandle,
            cdb: *const u8,
            cdb_len: u8,
            data_buf: *mut u8,
            data_len: u64,
            direction: u8,
            timeout_ms: u32,
            sense_buf: *mut u8,
            sense_buf_len: usize,
            scsi_status_out: *mut u8,
            service_response_out: *mut u8,
            transferred_out: *mut u64,
        ) -> i32;
        fn macudf_close_drive(handle: *mut MacScsiHandle);
        fn macudf_start_optical_mount_blocker() -> *mut MacMountBlocker;
        fn macudf_blocker_set_enabled(blocker: *mut MacMountBlocker, enabled: i32);
        fn macudf_blocker_allow_and_mount_bsd(
            blocker: *mut MacMountBlocker,
            bsd_name: *const c_char,
        ) -> i32;
        fn macudf_blocker_clear_allowlist(blocker: *mut MacMountBlocker);
        fn macudf_stop_optical_mount_blocker(blocker: *mut MacMountBlocker);
    }

    /// RAII guard that selectively intercepts macOS DiskArbitration auto-mounts on optical discs
    /// managed by MacUDF while allowing Audio CDs, ISO-9660, HFS/FAT, and allowlisted discs through.
    pub struct OpticalMountBlocker {
        raw: *mut MacMountBlocker,
    }

    unsafe impl Send for OpticalMountBlocker {}
    unsafe impl Sync for OpticalMountBlocker {}

    impl OpticalMountBlocker {
        pub fn start() -> Option<Self> {
            let raw = unsafe { macudf_start_optical_mount_blocker() };
            if raw.is_null() {
                None
            } else {
                Some(Self { raw })
            }
        }

        pub fn set_enabled(&self, enabled: bool) {
            if !self.raw.is_null() {
                unsafe { macudf_blocker_set_enabled(self.raw, if enabled { 1 } else { 0 }) };
            }
        }

        pub fn allow_and_mount_bsd(&self, bsd_name: &str) -> bool {
            if self.raw.is_null() {
                return false;
            }
            let Ok(c_bsd) = CString::new(bsd_name) else {
                return false;
            };
            unsafe { macudf_blocker_allow_and_mount_bsd(self.raw, c_bsd.as_ptr()) == 0 }
        }

        pub fn clear_allowlist(&self) {
            if !self.raw.is_null() {
                unsafe { macudf_blocker_clear_allowlist(self.raw) };
            }
        }
    }

    impl Drop for OpticalMountBlocker {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                unsafe { macudf_stop_optical_mount_blocker(self.raw) };
                self.raw = std::ptr::null_mut();
            }
        }
    }

    fn c_buf_to_string(buf: &[c_char]) -> String {
        let bytes: Vec<u8> = buf
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).trim().to_string()
    }

    /// List all optical drives currently attached to macOS (`IOSCSIMultimediaCommandsDevice`).
    /// Cheap enough for frequent polling: `exclusive_available` is not probed (reported `true`).
    pub fn list_drives() -> Result<Vec<SystemDriveInfo>> {
        list_drives_impl(false)
    }

    /// Like [`list_drives`] but also probes `exclusive_available` (creates an MMC user client per
    /// drive, which costs an Authorization round trip; use for diagnostics only).
    pub fn list_drives_detailed() -> Result<Vec<SystemDriveInfo>> {
        list_drives_impl(true)
    }

    fn list_drives_impl(check_exclusive: bool) -> Result<Vec<SystemDriveInfo>> {
        let mut raw: Vec<MacOpticalDriveInfo> = (0..16)
            .map(|_| MacOpticalDriveInfo {
                registry_entry_id: 0,
                vendor: [0; 64],
                product: [0; 64],
                revision: [0; 32],
                bsd_name: [0; 64],
                volume_kind: [0; 32],
                has_media: 0,
                is_mounted: 0,
                exclusive_available: 0,
            })
            .collect();

        let count =
            unsafe { macudf_list_drives(raw.as_mut_ptr(), raw.len(), check_exclusive as i32) };
        if count < 0 {
            return Err(MmcError::Transport {
                code: count,
                message: "IOKit enumeration of IOSCSIMultimediaCommandsDevice failed".into(),
            });
        }
        let n = (count as usize).min(raw.len());
        let mut out = Vec::with_capacity(n);
        for item in &raw[..n] {
            let bsd = c_buf_to_string(&item.bsd_name);
            let vkind = c_buf_to_string(&item.volume_kind);
            out.push(SystemDriveInfo {
                registry_entry_id: item.registry_entry_id,
                vendor: c_buf_to_string(&item.vendor),
                product: c_buf_to_string(&item.product),
                revision: c_buf_to_string(&item.revision),
                bsd_name: if bsd.is_empty() { None } else { Some(bsd) },
                volume_kind: if vkind.is_empty() { None } else { Some(vkind) },
                has_media: item.has_media != 0,
                is_mounted: item.is_mounted != 0,
                exclusive_available: item.exclusive_available != 0,
            });
        }
        Ok(out)
    }

    /// Fast takeover (experimental): enable/disable grabbing newly inserted media before the
    /// macOS filesystem probe (see `macos_scsi.c`). Requires the mount blocker thread running.
    pub fn preclaim_set_enabled(enabled: bool) {
        unsafe { macudf_preclaim_set_enabled(enabled as i32) }
    }

    /// Arm a one-shot takeover for the next disc inserted into `drive_entry_id` (call when the
    /// drive is known to be empty).
    pub fn preclaim_arm(drive_entry_id: u64) {
        unsafe { macudf_preclaim_arm(drive_entry_id) }
    }

    /// `Some(generation)` while a preclaimed handle for this drive awaits `open_drive`.
    pub fn preclaim_pending(drive_entry_id: u64) -> Option<u64> {
        match unsafe { macudf_preclaim_generation(drive_entry_id) } {
            0 => None,
            g => Some(g),
        }
    }

    pub struct MacOpticalTransport {
        handle: *mut MacScsiHandle,
    }

    // Handle is exclusively owned and synchronized through &mut self.
    unsafe impl Send for MacOpticalTransport {}

    impl MacOpticalTransport {
        pub fn open(registry_entry_id: u64, unmount_first: bool) -> Result<Self> {
            let mut io_ret: i32 = 0;
            let mut err_buf = [0 as c_char; 512];
            let handle = unsafe {
                macudf_open_drive(
                    registry_entry_id,
                    if unmount_first { 1 } else { 0 },
                    &mut io_ret,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if handle.is_null() {
                let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                    .to_string_lossy()
                    .into_owned();
                return Err(MmcError::Transport {
                    code: io_ret,
                    message: msg,
                });
            }
            Ok(Self { handle })
        }

        pub fn open_drive(registry_entry_id: u64, unmount_first: bool) -> Result<MmcDrive<Self>> {
            Ok(MmcDrive::new(Self::open(registry_entry_id, unmount_first)?))
        }
    }

    impl Drop for MacOpticalTransport {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe { macudf_close_drive(self.handle) };
                self.handle = std::ptr::null_mut();
            }
        }
    }

    impl ScsiTransport for MacOpticalTransport {
        fn execute_cdb(
            &mut self,
            cdb: &[u8],
            data: &mut [u8],
            direction: DataDirection,
            timeout_ms: u32,
        ) -> Result<ScsiResponse> {
            let dir = match direction {
                DataDirection::None => MACUDF_SCSI_DIR_NONE,
                DataDirection::Read => MACUDF_SCSI_DIR_READ,
                DataDirection::Write => MACUDF_SCSI_DIR_WRITE,
            };
            let mut sense_buf = [0u8; 32];
            let mut scsi_status: u8 = 0;
            let mut service_response: u8 = 0;
            let mut transferred: u64 = 0;

            let data_ptr = if data.is_empty() {
                std::ptr::null_mut()
            } else {
                data.as_mut_ptr()
            };

            let kr = unsafe {
                macudf_exec_cdb(
                    self.handle,
                    cdb.as_ptr(),
                    cdb.len() as u8,
                    data_ptr,
                    data.len() as u64,
                    dir,
                    timeout_ms,
                    sense_buf.as_mut_ptr(),
                    sense_buf.len(),
                    &mut scsi_status,
                    &mut service_response,
                    &mut transferred,
                )
            };
            if kr != 0 {
                return Err(MmcError::Transport {
                    code: kr,
                    message: format!("ExecuteTaskSync IOReturn=0x{:08X}", kr),
                });
            }
            let sense = if scsi_status != 0 {
                SenseData::parse(&sense_buf)
            } else {
                None
            };
            Ok(ScsiResponse {
                scsi_status,
                service_response,
                transferred,
                sense,
            })
        }
    }
}

#[cfg(target_os = "macos")]
pub use imp::{
    MacOpticalTransport, OpticalMountBlocker, list_drives, list_drives_detailed, preclaim_arm,
    preclaim_pending, preclaim_set_enabled,
};
