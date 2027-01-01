#ifndef MACUDF_MACOS_SCSI_H
#define MACUDF_MACOS_SCSI_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct MacOpticalDriveInfo {
    uint64_t registry_entry_id;
    char vendor[64];
    char product[64];
    char revision[32];
    char bsd_name[64];
    char volume_kind[32];
    int32_t has_media;
    int32_t is_mounted;
    int32_t exclusive_available;
} MacOpticalDriveInfo;

typedef struct MacScsiHandle MacScsiHandle;

/* Direction constants matching SCSI transfer direction */
#define MACUDF_SCSI_DIR_NONE 0
#define MACUDF_SCSI_DIR_READ 1
#define MACUDF_SCSI_DIR_WRITE 2

/* Enumerate all optical drives (IOSCSIMultimediaCommandsDevice).
 * Returns number of drives written (up to max_count), or negative on error. */
int32_t macudf_list_drives(MacOpticalDriveInfo *out_drives, size_t max_count, int32_t check_exclusive);

/* Open a drive by its IORegistry entry ID.
 * If unmount_first != 0, unmounts any BSD volumes belonging to this drive via DiskArbitration.
 * Returns NULL on failure and writes error code / message to err_out / err_msg. */
MacScsiHandle *macudf_open_drive(
    uint64_t registry_entry_id,
    int32_t unmount_first,
    int32_t *io_return_out,
    char *err_msg,
    size_t err_msg_len
);

/* Fast takeover (experimental): grab exclusive access to newly inserted media before the macOS
 * filesystem probe does. `arm` is one-shot per insertion; `generation` is non-zero while a
 * preclaimed handle for the drive is waiting to be picked up by macudf_open_drive(). */
void macudf_preclaim_set_enabled(int32_t enabled);
void macudf_preclaim_arm(uint64_t drive_entry_id);
uint64_t macudf_preclaim_generation(uint64_t drive_entry_id);

/* Execute a raw SCSI CDB synchronously.
 * Returns 0 on IOKit transport success (check scsi_status_out for CHECK CONDITION etc.),
 * or non-zero IOReturn on transport/IOKit error. */
int32_t macudf_exec_cdb(
    MacScsiHandle *handle,
    const uint8_t *cdb,
    uint8_t cdb_len,
    uint8_t *data_buf,
    uint64_t data_len,
    uint8_t direction,
    uint32_t timeout_ms,
    uint8_t *sense_buf,
    size_t sense_buf_len,
    uint8_t *scsi_status_out,
    uint8_t *service_response_out,
    uint64_t *transferred_out
);

/* Release exclusive access and free handle. */
void macudf_close_drive(MacScsiHandle *handle);

/* Start/stop a selective DiskArbitration mount-approval blocker for optical media (CD/DVD/BD):
 * - Automatically allows Audio CDs (cddafs), ISO-9660 (cd9660), HFS/APFS/FAT/exFAT/NTFS discs
 * - Can be toggled dynamically (disabled when auto-mount is turned off)
 * - Supports allowlisting & handing back unmanaged discs (e.g. commercial DVD-Video) to macOS */
typedef struct MacMountBlocker MacMountBlocker;
MacMountBlocker *macudf_start_optical_mount_blocker(void);
void macudf_blocker_set_enabled(MacMountBlocker *blocker, int32_t enabled);
int32_t macudf_blocker_allow_and_mount_bsd(MacMountBlocker *blocker, const char *bsd_name);
void macudf_blocker_clear_allowlist(MacMountBlocker *blocker);
void macudf_stop_optical_mount_blocker(MacMountBlocker *blocker);

#ifdef __cplusplus
}
#endif

#endif /* MACUDF_MACOS_SCSI_H */
