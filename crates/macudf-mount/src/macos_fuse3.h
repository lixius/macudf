#ifndef MACUDF_MACOS_FUSE3_H
#define MACUDF_MACOS_FUSE3_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct MacUdfStat {
    uint64_t ino;
    uint64_t size;
    uint32_t mode;
    uint32_t nlink;
    int64_t atime_sec;
    int64_t mtime_sec;
    int64_t ctime_sec;
} MacUdfStat;

typedef struct MacUdfStatFs {
    uint64_t block_size;
    uint64_t total_blocks;
    uint64_t free_blocks;
    uint64_t avail_blocks;
    uint64_t total_files;
    uint64_t free_files;
} MacUdfStatFs;

typedef int (*MacUdfDirEmitFn)(void *emit_ctx, const char *name, const MacUdfStat *st);

/* Rust callback table invoked by the C libfuse3 adapter. All functions return 0 on success
 * or a negative POSIX errno (-ENOENT, -EIO, ...), except read/write which return byte count >= 0
 * or negative errno. */
typedef struct MacUdfFuseCallbacks {
    void *ctx;
    int (*getattr)(void *ctx, const char *path, MacUdfStat *out_st);
    int (*readdir)(void *ctx, const char *path, MacUdfDirEmitFn emit, void *emit_ctx);
    int (*read)(void *ctx, const char *path, uint8_t *buf, size_t size, int64_t offset);
    int (*write)(void *ctx, const char *path, const uint8_t *buf, size_t size, int64_t offset);
    int (*create)(void *ctx, const char *path, uint32_t mode);
    int (*mkdir)(void *ctx, const char *path, uint32_t mode);
    int (*unlink)(void *ctx, const char *path);
    int (*rmdir)(void *ctx, const char *path);
    int (*rename)(void *ctx, const char *from, const char *to);
    int (*truncate)(void *ctx, const char *path, int64_t new_size);
    int (*utimens)(void *ctx, const char *path, int64_t mtime_sec);
    int (*statfs)(void *ctx, MacUdfStatFs *out_sf);
    /* Returns 1 if this writable open handle was tracked (non-ephemeral), 0 otherwise. */
    int (*open_write)(void *ctx, const char *path);
    void (*release_write)(void *ctx);
} MacUdfFuseCallbacks;

typedef struct MacFuse3Session MacFuse3Session;

/* Returns 1 if macFUSE 5 libfuse3 dylib is available on this machine, 0 otherwise. */
int32_t macudf_fuse3_is_available(void);

/* Mount a filesystem via dynamically loaded macFUSE 5 (libfuse3, -o backend=fskit[,local]).
 * Returns session handle on success (ready to run loop), or NULL on failure with err_msg filled. */
MacFuse3Session *macudf_fuse3_mount(
    const char *mountpoint,
    const char *volname,
    int32_t use_fskit_backend,
    int32_t use_local_mode,
    const MacUdfFuseCallbacks *callbacks,
    char *err_msg,
    size_t err_msg_len
);

/* Run the blocking FUSE event loop until unmounted or macudf_fuse3_stop() is called. */
int32_t macudf_fuse3_run_loop(MacFuse3Session *session);

/* Request the FUSE loop to exit cleanly. */
void macudf_fuse3_stop(MacFuse3Session *session);

/* Unmount and destroy the FUSE session handle. */
void macudf_fuse3_destroy(MacFuse3Session *session);

#ifdef __cplusplus
}
#endif

#endif /* MACUDF_MACOS_FUSE3_H */
