#include "macos_scsi.h"

#include <CoreFoundation/CoreFoundation.h>
#include <DiskArbitration/DiskArbitration.h>
#include <IOKit/IOBSD.h>
#include <IOKit/IOCFPlugIn.h>
#include <IOKit/IOKitLib.h>
#include <IOKit/scsi/SCSITaskLib.h>
#include <IOKit/storage/IOMedia.h>

#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <unistd.h>

struct MacScsiHandle {
    io_service_t service;
    IOCFPlugInInterface **plugin;
    MMCDeviceInterface **mmc;
    SCSITaskDeviceInterface **device;
    int32_t has_exclusive;
};

static void copy_cfstring_trimmed(CFTypeRef value, char *dst, size_t dst_len) {
    if (!dst || dst_len == 0) return;
    dst[0] = '\0';
    if (!value || CFGetTypeID(value) != CFStringGetTypeID()) return;
    if (!CFStringGetCString((CFStringRef)value, dst, (CFIndex)dst_len, kCFStringEncodingUTF8)) {
        dst[0] = '\0';
        return;
    }
    /* Trim trailing whitespace */
    size_t len = strlen(dst);
    while (len > 0 && (dst[len - 1] == ' ' || dst[len - 1] == '\t' || dst[len - 1] == '\r' || dst[len - 1] == '\n')) {
        dst[--len] = '\0';
    }
}

static void extract_string_prop(io_registry_entry_t entry, CFStringRef key, char *dst, size_t dst_len) {
    CFTypeRef prop = IORegistryEntrySearchCFProperty(
        entry,
        kIOServicePlane,
        key,
        kCFAllocatorDefault,
        kIORegistryIterateRecursively | kIORegistryIterateParents
    );
    if (prop) {
        copy_cfstring_trimmed(prop, dst, dst_len);
        CFRelease(prop);
    }
}

static void find_child_bsd_media(
    io_service_t service,
    char *bsd_name,
    size_t bsd_name_len,
    char *volume_kind,
    size_t volume_kind_len,
    int32_t *has_media,
    int32_t *is_mounted
) {
    bsd_name[0] = '\0';
    if (volume_kind && volume_kind_len > 0) volume_kind[0] = '\0';
    *has_media = 0;
    *is_mounted = 0;

    io_iterator_t iter = IO_OBJECT_NULL;
    kern_return_t kr = IORegistryEntryCreateIterator(
        service,
        kIOServicePlane,
        kIORegistryIterateRecursively,
        &iter
    );
    if (kr != KERN_SUCCESS) return;

    io_registry_entry_t child;
    while ((child = IOIteratorNext(iter)) != IO_OBJECT_NULL) {
        if (IOObjectConformsTo(child, kIOMediaClass)) {
            CFTypeRef whole_ref = IORegistryEntryCreateCFProperty(child, CFSTR(kIOMediaWholeKey), kCFAllocatorDefault, 0);
            int is_whole = 0;
            if (whole_ref && CFGetTypeID(whole_ref) == CFBooleanGetTypeID()) {
                is_whole = CFBooleanGetValue((CFBooleanRef)whole_ref) ? 1 : 0;
            }
            if (whole_ref) CFRelease(whole_ref);

            CFTypeRef bsd_ref = IORegistryEntryCreateCFProperty(child, CFSTR(kIOBSDNameKey), kCFAllocatorDefault, 0);
            if (bsd_ref) {
                char candidate[64];
                copy_cfstring_trimmed(bsd_ref, candidate, sizeof(candidate));
                CFRelease(bsd_ref);
                if (candidate[0] != '\0') {
                    *has_media = 1;
                    if (is_whole || bsd_name[0] == '\0') {
                        snprintf(bsd_name, bsd_name_len, "%s", candidate);
                    }
                }
            }
        }
        IOObjectRelease(child);
    }
    IOObjectRelease(iter);

    if (bsd_name[0] != '\0') {
        struct statfs *mounts = NULL;
        int count = getmntinfo(&mounts, MNT_NOWAIT);
        char prefix[80];
        snprintf(prefix, sizeof(prefix), "/dev/%s", bsd_name);
        size_t plen = strlen(prefix);
        for (int i = 0; i < count; i++) {
            if (strncmp(mounts[i].f_mntfromname, prefix, plen) == 0 &&
                (mounts[i].f_mntfromname[plen] == '\0' || mounts[i].f_mntfromname[plen] == 's')) {
                *is_mounted = 1;
                if (volume_kind && volume_kind_len > 0 && mounts[i].f_fstypename[0] != '\0') {
                    snprintf(volume_kind, volume_kind_len, "%s", mounts[i].f_fstypename);
                }
                break;
            }
        }
        if (volume_kind && volume_kind_len > 0 && volume_kind[0] == '\0') {
            DASessionRef session = DASessionCreate(kCFAllocatorDefault);
            if (session) {
                DADiskRef disk = DADiskCreateFromBSDName(kCFAllocatorDefault, session, bsd_name);
                if (disk) {
                    CFDictionaryRef desc = DADiskCopyDescription(disk);
                    if (desc) {
                        CFTypeRef kind_ref = CFDictionaryGetValue(desc, kDADiskDescriptionVolumeKindKey);
                        if (kind_ref) {
                            copy_cfstring_trimmed(kind_ref, volume_kind, volume_kind_len);
                        }
                        CFRelease(desc);
                    }
                    CFRelease(disk);
                }
                CFRelease(session);
            }
        }
    }
}

typedef struct UnmountCtx {
    int done;
    int status;
} UnmountCtx;

static void unmount_callback(DADiskRef disk, DADissenterRef dissenter, void *context) {
    (void)disk;
    UnmountCtx *ctx = (UnmountCtx *)context;
    if (dissenter) {
        ctx->status = (int)DADissenterGetStatus(dissenter);
    } else {
        ctx->status = 0;
    }
    ctx->done = 1;
    CFRunLoopStop(CFRunLoopGetCurrent());
}

static int unmount_bsd_disk(const char *bsd_name) {
    if (!bsd_name || bsd_name[0] == '\0') return 0;

    DASessionRef session = DASessionCreate(kCFAllocatorDefault);
    if (!session) return -1;

    DADiskRef disk = DADiskCreateFromBSDName(kCFAllocatorDefault, session, bsd_name);
    if (!disk) {
        CFRelease(session);
        return -1;
    }

    UnmountCtx ctx = {0, 0};
    DASessionScheduleWithRunLoop(session, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
    DADiskUnmount(
        disk,
        kDADiskUnmountOptionWhole | kDADiskUnmountOptionForce,
        unmount_callback,
        &ctx
    );

    /* Wait up to 1.5 seconds for unmount callback */
    for (int i = 0; i < 15 && !ctx.done; i++) {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.1, true);
    }

    DASessionUnscheduleFromRunLoop(session, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
    CFRelease(disk);
    CFRelease(session);
    return ctx.done ? ctx.status : -2;
}

static void extract_device_char(io_registry_entry_t entry, CFStringRef char_key, CFStringRef fallback_key, char *dst, size_t dst_len) {
    dst[0] = '\0';
    CFTypeRef dict_ref = IORegistryEntryCreateCFProperty(entry, CFSTR("Device Characteristics"), kCFAllocatorDefault, 0);
    if (dict_ref) {
        if (CFGetTypeID(dict_ref) == CFDictionaryGetTypeID()) {
            CFTypeRef val = CFDictionaryGetValue((CFDictionaryRef)dict_ref, char_key);
            if (val) {
                copy_cfstring_trimmed(val, dst, dst_len);
            }
        }
        CFRelease(dict_ref);
    }
    if (dst[0] == '\0' && fallback_key) {
        extract_string_prop(entry, fallback_key, dst, dst_len);
    }
}

static CFMutableDictionaryRef create_optical_matching_dict(void) {
    CFMutableDictionaryRef matching = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    CFMutableDictionaryRef prop_match = CFDictionaryCreateMutable(
        kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    if (!matching || !prop_match) {
        if (matching) CFRelease(matching);
        if (prop_match) CFRelease(prop_match);
        return NULL;
    }
    CFDictionarySetValue(prop_match, CFSTR(kIOPropertySCSITaskDeviceCategory), CFSTR(kIOPropertySCSITaskAuthoringDevice));
    CFDictionarySetValue(matching, CFSTR(kIOPropertyMatchKey), prop_match);
    CFRelease(prop_match);
    return matching;
}

int32_t macudf_list_drives(MacOpticalDriveInfo *out_drives, size_t max_count, int32_t check_exclusive) {
    CFMutableDictionaryRef matching = create_optical_matching_dict();
    if (!matching) return -1;

    io_iterator_t iter = IO_OBJECT_NULL;
    kern_return_t kr = IOServiceGetMatchingServices(kIOMainPortDefault, matching, &iter);
    if (kr != KERN_SUCCESS) return -2;

    int32_t count = 0;
    io_service_t service;
    while ((service = IOIteratorNext(iter)) != IO_OBJECT_NULL) {
        if (out_drives && (size_t)count < max_count) {
            MacOpticalDriveInfo *info = &out_drives[count];
            memset(info, 0, sizeof(*info));

            uint64_t entry_id = 0;
            IORegistryEntryGetRegistryEntryID(service, &entry_id);
            info->registry_entry_id = entry_id;

            extract_device_char(service, CFSTR("Vendor Name"), CFSTR("Vendor Identification"), info->vendor, sizeof(info->vendor));
            extract_device_char(service, CFSTR("Product Name"), CFSTR("Product Identification"), info->product, sizeof(info->product));
            extract_device_char(service, CFSTR("Product Revision Level"), CFSTR("Product Revision Level"), info->revision, sizeof(info->revision));

            find_child_bsd_media(
                service,
                info->bsd_name,
                sizeof(info->bsd_name),
                info->volume_kind,
                sizeof(info->volume_kind),
                &info->has_media,
                &info->is_mounted
            );

            /* Check exclusive availability via kIOMMCDeviceUserClientTypeID -> MMCDeviceInterface -> SCSITaskDeviceInterface.
             * Expensive (creates an MMC user client + Authorization round trip per call), so the frequent
             * status polls skip it; only explicit diagnostics ask for it. */
            info->exclusive_available = 1;
            IOCFPlugInInterface **plugin = NULL;
            SInt32 score = 0;
            if (check_exclusive && IOCreatePlugInInterfaceForService(
                    service,
                    kIOMMCDeviceUserClientTypeID,
                    kIOCFPlugInInterfaceID,
                    &plugin,
                    &score) == kIOReturnSuccess && plugin != NULL) {
                MMCDeviceInterface **mmc = NULL;
                if ((*plugin)->QueryInterface(
                        plugin,
                        CFUUIDGetUUIDBytes(kIOMMCDeviceInterfaceID),
                        (LPVOID *)&mmc) == S_OK && mmc != NULL) {
                    SCSITaskDeviceInterface **dev = (*mmc)->GetSCSITaskDeviceInterface(mmc);
                    if (dev != NULL) {
                        info->exclusive_available = (*dev)->IsExclusiveAccessAvailable(dev) ? 1 : 0;
                        (*dev)->Release(dev);
                    }
                    (*mmc)->Release(mmc);
                }
                IODestroyPlugInInterface(plugin);
            }
        }
        count++;
        IOObjectRelease(service);
    }

    IOObjectRelease(iter);
    return count;
}

/* ---------------------------------------------------------------------------------------------
 * Fast takeover ("preclaim", experimental).
 *
 * When a disc is inserted, DiskArbitration immediately runs its own filesystem probe
 * (`udf.util -p`). On CD-R/DVD-R with an open session that probe reads the unwritten tail and the
 * drive retries for ~2 minutes, holding the media so MacUDF cannot get exclusive access.
 * If armed (the drive was seen empty), we react to the IOKit first-publish of the new IOMedia and
 * grab exclusive access before the probe opens the device. The handle is parked here and handed
 * to the next `macudf_open_drive()` for that drive.
 * ------------------------------------------------------------------------------------------- */
static pthread_mutex_t g_pre_lock = PTHREAD_MUTEX_INITIALIZER;
static int g_pre_enabled = 0;
static uint64_t g_pre_armed_drive = 0;
static uint64_t g_pre_drive = 0;
static MacScsiHandle *g_pre_handle = NULL;
static uint64_t g_pre_generation = 0;

void macudf_preclaim_set_enabled(int32_t enabled) {
    pthread_mutex_lock(&g_pre_lock);
    g_pre_enabled = enabled ? 1 : 0;
    if (!g_pre_enabled) g_pre_armed_drive = 0;
    pthread_mutex_unlock(&g_pre_lock);
}

void macudf_preclaim_arm(uint64_t drive_entry_id) {
    pthread_mutex_lock(&g_pre_lock);
    if (g_pre_enabled) g_pre_armed_drive = drive_entry_id;
    pthread_mutex_unlock(&g_pre_lock);
}

uint64_t macudf_preclaim_generation(uint64_t drive_entry_id) {
    pthread_mutex_lock(&g_pre_lock);
    uint64_t gen = (g_pre_handle && g_pre_drive == drive_entry_id) ? g_pre_generation : 0;
    pthread_mutex_unlock(&g_pre_lock);
    return gen;
}

static MacScsiHandle *take_preclaimed(uint64_t drive_entry_id) {
    MacScsiHandle *h = NULL;
    pthread_mutex_lock(&g_pre_lock);
    if (g_pre_handle && g_pre_drive == drive_entry_id) {
        h = g_pre_handle;
        g_pre_handle = NULL;
        g_pre_drive = 0;
    }
    pthread_mutex_unlock(&g_pre_lock);
    return h;
}

MacScsiHandle *macudf_open_drive(
    uint64_t registry_entry_id,
    int32_t unmount_first,
    int32_t *io_return_out,
    char *err_msg,
    size_t err_msg_len
) {
    if (io_return_out) *io_return_out = 0;
    if (err_msg && err_msg_len > 0) err_msg[0] = '\0';

    MacScsiHandle *pre = take_preclaimed(registry_entry_id);
    if (pre) {
        return pre;
    }

    CFMutableDictionaryRef matching = IORegistryEntryIDMatching(registry_entry_id);
    if (!matching) {
        if (err_msg) snprintf(err_msg, err_msg_len, "IORegistryEntryIDMatching failed");
        return NULL;
    }

    io_service_t service = IOServiceGetMatchingService(kIOMainPortDefault, matching);
    if (service == IO_OBJECT_NULL) {
        if (err_msg) snprintf(err_msg, err_msg_len, "Optical drive entry 0x%llx not found", (unsigned long long)registry_entry_id);
        return NULL;
    }

    if (unmount_first) {
        char bsd_name[64];
        int32_t has_media = 0, is_mounted = 0;
        find_child_bsd_media(service, bsd_name, sizeof(bsd_name), NULL, 0, &has_media, &is_mounted);
        if (is_mounted && bsd_name[0] != '\0') {
            int um_err = unmount_bsd_disk(bsd_name);
            if (um_err != 0) {
                if (err_msg) snprintf(err_msg, err_msg_len, "Warning: unmount %s returned 0x%x", bsd_name, um_err);
            }
        }
    }

    IOCFPlugInInterface **plugin = NULL;
    SInt32 score = 0;
    IOReturn kr = IOCreatePlugInInterfaceForService(
        service,
        kIOMMCDeviceUserClientTypeID,
        kIOCFPlugInInterfaceID,
        &plugin,
        &score
    );
    if (kr != kIOReturnSuccess || plugin == NULL) {
        if (io_return_out) *io_return_out = kr;
        if (err_msg) snprintf(err_msg, err_msg_len, "IOCreatePlugInInterfaceForService(MMC) failed: 0x%08x", kr);
        IOObjectRelease(service);
        return NULL;
    }

    MMCDeviceInterface **mmc = NULL;
    HRESULT hr = (*plugin)->QueryInterface(
        plugin,
        CFUUIDGetUUIDBytes(kIOMMCDeviceInterfaceID),
        (LPVOID *)&mmc
    );
    if (hr != S_OK || mmc == NULL) {
        if (io_return_out) *io_return_out = (int32_t)hr;
        if (err_msg) snprintf(err_msg, err_msg_len, "QueryInterface(MMCDeviceInterface) failed: 0x%08x", (unsigned)hr);
        IODestroyPlugInInterface(plugin);
        IOObjectRelease(service);
        return NULL;
    }

    SCSITaskDeviceInterface **device = (*mmc)->GetSCSITaskDeviceInterface(mmc);
    if (device == NULL) {
        if (io_return_out) *io_return_out = kIOReturnNoDevice;
        if (err_msg) snprintf(err_msg, err_msg_len, "MMCDeviceInterface::GetSCSITaskDeviceInterface returned NULL");
        (*mmc)->Release(mmc);
        IODestroyPlugInInterface(plugin);
        IOObjectRelease(service);
        return NULL;
    }

    kr = (*device)->ObtainExclusiveAccess(device);
    for (int attempt = 0; attempt < 5 && kr == kIOReturnBusy; attempt++) {
        if (unmount_first) {
            char bsd_name[64];
            int32_t has_media = 0, is_mounted = 0;
            find_child_bsd_media(service, bsd_name, sizeof(bsd_name), NULL, 0, &has_media, &is_mounted);
            if (is_mounted && bsd_name[0] != '\0') {
                unmount_bsd_disk(bsd_name);
            }
        }
        usleep(150000);
        kr = (*device)->ObtainExclusiveAccess(device);
    }
    if (kr != kIOReturnSuccess) {
        if (io_return_out) *io_return_out = kr;
        if (err_msg) {
            if (kr == kIOReturnBusy) {
                snprintf(err_msg, err_msg_len,
                    "ObtainExclusiveAccess returned kIOReturnBusy (media still mounted? try `diskutil unmountDisk`)");
            } else if (kr == kIOReturnExclusiveAccess) {
                snprintf(err_msg, err_msg_len,
                    "ObtainExclusiveAccess returned kIOReturnExclusiveAccess (another app holds the drive)");
            } else if (kr == kIOReturnNotPermitted || kr == kIOReturnNotPrivileged) {
                snprintf(err_msg, err_msg_len,
                    "ObtainExclusiveAccess permission denied (0x%08x): grant Full Disk Access to Terminal/App", kr);
            } else {
                snprintf(err_msg, err_msg_len, "ObtainExclusiveAccess failed: 0x%08x", kr);
            }
        }
        (*device)->Release(device);
        (*mmc)->Release(mmc);
        IODestroyPlugInInterface(plugin);
        IOObjectRelease(service);
        return NULL;
    }

    MacScsiHandle *handle = (MacScsiHandle *)calloc(1, sizeof(MacScsiHandle));
    if (!handle) {
        (*device)->ReleaseExclusiveAccess(device);
        (*device)->Release(device);
        (*mmc)->Release(mmc);
        IODestroyPlugInInterface(plugin);
        IOObjectRelease(service);
        return NULL;
    }

    handle->service = service;
    handle->plugin = plugin;
    handle->mmc = mmc;
    handle->device = device;
    handle->has_exclusive = 1;
    return handle;
}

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
) {
    if (!handle || !handle->device || !cdb || cdb_len == 0 || cdb_len > 16) {
        return kIOReturnBadArgument;
    }
    if (scsi_status_out) *scsi_status_out = 0;
    if (service_response_out) *service_response_out = 0;
    if (transferred_out) *transferred_out = 0;
    if (sense_buf && sense_buf_len > 0) memset(sense_buf, 0, sense_buf_len);

    SCSITaskInterface **task = (*handle->device)->CreateSCSITask(handle->device);
    if (!task) {
        return kIOReturnNoMemory;
    }

    UInt8 local_cdb[16] = {0};
    memcpy(local_cdb, cdb, cdb_len);
    IOReturn kr = (*task)->SetCommandDescriptorBlock(task, local_cdb, cdb_len);
    if (kr != kIOReturnSuccess) {
        (*task)->Release(task);
        return kr;
    }

    UInt8 xfer_dir = kSCSIDataTransfer_NoDataTransfer;
    if (direction == MACUDF_SCSI_DIR_READ) {
        xfer_dir = kSCSIDataTransfer_FromTargetToInitiator;
    } else if (direction == MACUDF_SCSI_DIR_WRITE) {
        xfer_dir = kSCSIDataTransfer_FromInitiatorToTarget;
    }

    if (xfer_dir != kSCSIDataTransfer_NoDataTransfer && data_buf && data_len > 0) {
        SCSITaskSGElement sg;
        sg.address = (mach_vm_address_t)(uintptr_t)data_buf;
        sg.length = (mach_vm_size_t)data_len;
        kr = (*task)->SetScatterGatherEntries(task, &sg, 1, data_len, xfer_dir);
    } else {
        kr = (*task)->SetScatterGatherEntries(task, NULL, 0, 0, kSCSIDataTransfer_NoDataTransfer);
    }
    if (kr != kIOReturnSuccess) {
        (*task)->Release(task);
        return kr;
    }

    kr = (*task)->SetTimeoutDuration(task, timeout_ms > 0 ? timeout_ms : 30000);
    if (kr != kIOReturnSuccess) {
        (*task)->Release(task);
        return kr;
    }

    SCSI_Sense_Data sense_data;
    memset(&sense_data, 0, sizeof(sense_data));
    SCSITaskStatus task_status = kSCSITaskStatus_GOOD;
    UInt64 realized = 0;

    kr = (*task)->ExecuteTaskSync(task, &sense_data, &task_status, &realized);
    SCSIServiceResponse service_resp = kSCSIServiceResponse_TASK_COMPLETE;
    (*task)->GetSCSIServiceResponse(task, &service_resp);

    if (scsi_status_out) *scsi_status_out = (uint8_t)task_status;
    if (service_response_out) *service_response_out = (uint8_t)service_resp;
    if (transferred_out) *transferred_out = (uint64_t)realized;
    if (sense_buf && sense_buf_len > 0) {
        size_t copy_len = sizeof(sense_data) < sense_buf_len ? sizeof(sense_data) : sense_buf_len;
        memcpy(sense_buf, &sense_data, copy_len);
    }

    (*task)->Release(task);
    return kr;
}

void macudf_close_drive(MacScsiHandle *handle) {
    if (!handle) return;
    if (handle->device) {
        if (handle->has_exclusive) {
            (*handle->device)->ReleaseExclusiveAccess(handle->device);
            handle->has_exclusive = 0;
        }
        (*handle->device)->Release(handle->device);
        handle->device = NULL;
    }
    if (handle->mmc) {
        (*handle->mmc)->Release(handle->mmc);
        handle->mmc = NULL;
    }
    if (handle->plugin) {
        IODestroyPlugInInterface(handle->plugin);
        handle->plugin = NULL;
    }
    if (handle->service != IO_OBJECT_NULL) {
        IOObjectRelease(handle->service);
        handle->service = IO_OBJECT_NULL;
    }
    free(handle);
}

/* --- Selective DiskArbitration optical auto-mount blocker --- */

#define MACUDF_MAX_ALLOWED_BSD 16

struct MacMountBlocker {
    pthread_t thread;
    pthread_mutex_t lock;
    DAApprovalSessionRef session;
    CFRunLoopRef run_loop;
    volatile int ready;
    volatile int stop;
    volatile int enabled;
    char allowed_bsd[MACUDF_MAX_ALLOWED_BSD][64];
    int allowed_count;
};

static int is_optical_media_tree(io_service_t media) {
    if (media == IO_OBJECT_NULL) return 0;
    if (IOObjectConformsTo(media, "IOCDMedia") ||
        IOObjectConformsTo(media, "IODVDMedia") ||
        IOObjectConformsTo(media, "IOBDMedia")) {
        return 1;
    }
    io_iterator_t parents = IO_OBJECT_NULL;
    if (IORegistryEntryCreateIterator(
            media,
            kIOServicePlane,
            kIORegistryIterateRecursively | kIORegistryIterateParents,
            &parents) != KERN_SUCCESS) {
        return 0;
    }
    int found = 0;
    io_registry_entry_t parent;
    while ((parent = IOIteratorNext(parents)) != IO_OBJECT_NULL) {
        if (IOObjectConformsTo(parent, "IOCDMedia") ||
            IOObjectConformsTo(parent, "IODVDMedia") ||
            IOObjectConformsTo(parent, "IOBDMedia") ||
            IOObjectConformsTo(parent, "IODVDServices") ||
            IOObjectConformsTo(parent, "IOCDServices") ||
            IOObjectConformsTo(parent, "IOBDServices")) {
            found = 1;
            IOObjectRelease(parent);
            break;
        }
        IOObjectRelease(parent);
    }
    IOObjectRelease(parents);
    return found;
}

/* Returns 1 if macOS DiskArbitration identified a non-UDF filesystem (Audio CD, ISO-9660, HFS, etc.)
 * that MacUDF does not manage and should immediately hand straight through to macOS! */
static int is_non_udf_volume_kind(DADiskRef disk) {
    CFDictionaryRef desc = DADiskCopyDescription(disk);
    if (!desc) return 0;
    int non_udf = 0;
    CFTypeRef kind_ref = CFDictionaryGetValue(desc, kDADiskDescriptionVolumeKindKey);
    if (kind_ref && CFGetTypeID(kind_ref) == CFStringGetTypeID()) {
        char kind[64];
        copy_cfstring_trimmed(kind_ref, kind, sizeof(kind));
        if (kind[0] != '\0' && strcasecmp(kind, "udf") != 0) {
            non_udf = 1;
        }
    }
    CFRelease(desc);
    return non_udf;
}

static int is_bsd_allowlisted(MacMountBlocker *b, const char *bsd) {
    if (!b || !bsd || bsd[0] == '\0') return 0;
    int allowed = 0;
    pthread_mutex_lock(&b->lock);
    for (int i = 0; i < b->allowed_count; i++) {
        size_t len = strlen(b->allowed_bsd[i]);
        if (len > 0 && strncmp(bsd, b->allowed_bsd[i], len) == 0 &&
            (bsd[len] == '\0' || bsd[len] == 's')) {
            allowed = 1;
            break;
        }
    }
    pthread_mutex_unlock(&b->lock);
    return allowed;
}

static DADissenterRef optical_mount_approval_cb(DADiskRef disk, void *context) {
    MacMountBlocker *b = (MacMountBlocker *)context;
    if (!b || !b->enabled) {
        return NULL;
    }
    const char *bsd = DADiskGetBSDName(disk);
    if (bsd && is_bsd_allowlisted(b, bsd)) {
        return NULL;
    }
    if (is_non_udf_volume_kind(disk)) {
        return NULL;
    }
    io_service_t media = DADiskCopyIOMedia(disk);
    int is_opt = is_optical_media_tree(media);
    if (media != IO_OBJECT_NULL) {
        IOObjectRelease(media);
    }
    if (is_opt) {
        return DADissenterCreate(
            kCFAllocatorDefault,
            kDAReturnExclusiveAccess,
            CFSTR("Managed by MacUDF")
        );
    }
    return NULL;
}

/* Walk up from an IOMedia to the MMC authoring device that `macudf_list_drives` reports. */
static uint64_t drive_entry_for_media(io_service_t media) {
    io_registry_entry_t cur = media;
    IOObjectRetain(cur);
    for (int depth = 0; depth < 16 && cur != IO_OBJECT_NULL; depth++) {
        CFTypeRef cat = IORegistryEntryCreateCFProperty(
            cur, CFSTR(kIOPropertySCSITaskDeviceCategory), kCFAllocatorDefault, 0);
        int is_authoring = 0;
        if (cat) {
            is_authoring = CFGetTypeID(cat) == CFStringGetTypeID() &&
                CFStringCompare((CFStringRef)cat, CFSTR(kIOPropertySCSITaskAuthoringDevice), 0) == kCFCompareEqualTo;
            CFRelease(cat);
        }
        if (is_authoring) {
            uint64_t id = 0;
            IORegistryEntryGetRegistryEntryID(cur, &id);
            IOObjectRelease(cur);
            return id;
        }
        io_registry_entry_t parent = IO_OBJECT_NULL;
        kern_return_t kr = IORegistryEntryGetParentEntry(cur, kIOServicePlane, &parent);
        IOObjectRelease(cur);
        cur = (kr == KERN_SUCCESS) ? parent : IO_OBJECT_NULL;
    }
    if (cur != IO_OBJECT_NULL) IOObjectRelease(cur);
    return 0;
}

static void optical_media_published_cb(void *refcon, io_iterator_t iter) {
    (void)refcon;
    io_service_t media;
    while ((media = IOIteratorNext(iter)) != IO_OBJECT_NULL) {
        int optical = IOObjectConformsTo(media, "IOCDMedia") ||
                      IOObjectConformsTo(media, "IODVDMedia") ||
                      IOObjectConformsTo(media, "IOBDMedia");
        uint64_t drive = optical ? drive_entry_for_media(media) : 0;
        IOObjectRelease(media);
        if (!drive) continue;

        pthread_mutex_lock(&g_pre_lock);
        int go = g_pre_enabled && g_pre_armed_drive == drive && g_pre_handle == NULL;
        if (go) g_pre_armed_drive = 0; /* one-shot: re-armed only after the drive is seen empty again */
        pthread_mutex_unlock(&g_pre_lock);
        if (!go) continue;

        int32_t io_ret = 0;
        char err[256];
        MacScsiHandle *h = macudf_open_drive(drive, 0, &io_ret, err, sizeof(err));
        if (h) {
            pthread_mutex_lock(&g_pre_lock);
            if (g_pre_handle) {
                pthread_mutex_unlock(&g_pre_lock);
                macudf_close_drive(h);
            } else {
                g_pre_handle = h;
                g_pre_drive = drive;
                g_pre_generation++;
                pthread_mutex_unlock(&g_pre_lock);
            }
        }
    }
}

static void *mount_blocker_thread(void *arg) {
    MacMountBlocker *b = (MacMountBlocker *)arg;
    b->run_loop = CFRunLoopGetCurrent();

    /* Fast takeover: watch for newly published optical media (armed per drive, see above). */
    IONotificationPortRef notify_port = IONotificationPortCreate(kIOMainPortDefault);
    io_iterator_t media_iter = IO_OBJECT_NULL;
    if (notify_port) {
        CFRunLoopAddSource(b->run_loop, IONotificationPortGetRunLoopSource(notify_port), kCFRunLoopDefaultMode);
        CFMutableDictionaryRef match = IOServiceMatching(kIOMediaClass);
        if (match) {
            CFDictionarySetValue(match, CFSTR(kIOMediaWholeKey), kCFBooleanTrue);
            if (IOServiceAddMatchingNotification(notify_port, kIOFirstPublishNotification, match,
                    optical_media_published_cb, NULL, &media_iter) == KERN_SUCCESS) {
                /* Drain the iterator to arm the notification; media present at startup is ignored. */
                io_service_t m;
                while ((m = IOIteratorNext(media_iter)) != IO_OBJECT_NULL) IOObjectRelease(m);
            }
        }
    }
    b->session = DAApprovalSessionCreate(kCFAllocatorDefault);
    if (b->session) {
        DARegisterDiskMountApprovalCallback(
            (DASessionRef)b->session,
            NULL,
            optical_mount_approval_cb,
            b
        );
        DAApprovalSessionScheduleWithRunLoop(b->session, b->run_loop, kCFRunLoopDefaultMode);
    }
    b->ready = 1;
    while (!b->stop) {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.25, false);
    }
    if (b->session) {
        DAApprovalSessionUnscheduleFromRunLoop(b->session, b->run_loop, kCFRunLoopDefaultMode);
        CFRelease(b->session);
        b->session = NULL;
    }
    if (media_iter != IO_OBJECT_NULL) IOObjectRelease(media_iter);
    if (notify_port) IONotificationPortDestroy(notify_port);
    return NULL;
}

MacMountBlocker *macudf_start_optical_mount_blocker(void) {
    MacMountBlocker *b = (MacMountBlocker *)calloc(1, sizeof(MacMountBlocker));
    if (!b) return NULL;
    pthread_mutex_init(&b->lock, NULL);
    b->enabled = 1;
    if (pthread_create(&b->thread, NULL, mount_blocker_thread, b) != 0) {
        pthread_mutex_destroy(&b->lock);
        free(b);
        return NULL;
    }
    for (int i = 0; i < 40 && !b->ready; i++) {
        usleep(10000);
    }
    return b;
}

void macudf_blocker_set_enabled(MacMountBlocker *blocker, int32_t enabled) {
    if (!blocker) return;
    blocker->enabled = enabled ? 1 : 0;
}

void macudf_blocker_clear_allowlist(MacMountBlocker *blocker) {
    if (!blocker) return;
    pthread_mutex_lock(&blocker->lock);
    blocker->allowed_count = 0;
    pthread_mutex_unlock(&blocker->lock);
}

static void mount_callback(DADiskRef disk, DADissenterRef dissenter, void *context) {
    (void)disk;
    UnmountCtx *ctx = (UnmountCtx *)context;
    if (dissenter) {
        ctx->status = (int)DADissenterGetStatus(dissenter);
    } else {
        ctx->status = 0;
    }
    ctx->done = 1;
    CFRunLoopStop(CFRunLoopGetCurrent());
}

int32_t macudf_blocker_allow_and_mount_bsd(MacMountBlocker *blocker, const char *bsd_name) {
    if (!blocker || !bsd_name || bsd_name[0] == '\0') return -1;

    pthread_mutex_lock(&blocker->lock);
    int exists = 0;
    for (int i = 0; i < blocker->allowed_count; i++) {
        if (strcmp(blocker->allowed_bsd[i], bsd_name) == 0) {
            exists = 1;
            break;
        }
    }
    if (!exists) {
        int slot = blocker->allowed_count < MACUDF_MAX_ALLOWED_BSD
            ? blocker->allowed_count++
            : (MACUDF_MAX_ALLOWED_BSD - 1);
        snprintf(blocker->allowed_bsd[slot], sizeof(blocker->allowed_bsd[slot]), "%s", bsd_name);
    }
    pthread_mutex_unlock(&blocker->lock);

    DASessionRef session = DASessionCreate(kCFAllocatorDefault);
    if (!session) return -2;
    DADiskRef disk = DADiskCreateFromBSDName(kCFAllocatorDefault, session, bsd_name);
    if (!disk) {
        CFRelease(session);
        return -3;
    }
    /* Schedule session on the current run loop and pump briefly so DiskArbitration actually
     * dispatches the mount request before the session is released. */
    UnmountCtx ctx = {0, 0};
    DASessionScheduleWithRunLoop(session, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
    DADiskMount(disk, NULL, kDADiskMountOptionWhole, mount_callback, &ctx);
    for (int i = 0; i < 15 && !ctx.done; i++) {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.1, true);
    }
    DASessionUnscheduleFromRunLoop(session, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
    CFRelease(disk);
    CFRelease(session);
    return ctx.done ? ctx.status : 0;
}

void macudf_stop_optical_mount_blocker(MacMountBlocker *blocker) {
    if (!blocker) return;
    blocker->stop = 1;
    if (blocker->run_loop) {
        CFRunLoopStop(blocker->run_loop);
    }
    pthread_join(blocker->thread, NULL);
    pthread_mutex_destroy(&blocker->lock);
    free(blocker);
}
