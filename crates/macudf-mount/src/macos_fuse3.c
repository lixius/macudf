#include "macos_fuse3.h"

#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

#ifdef HAVE_MACFUSE3_HEADERS

#define FUSE_USE_VERSION 31
#define FUSE_DARWIN_ENABLE_EXTENSIONS 0
#include <fuse.h>

#else

/*
 * Minimal binary-compatible ABI declarations for macFUSE 5 libfuse3 (FUSE_USE_VERSION=31,
 * FUSE_DARWIN_ENABLE_EXTENSIONS=0) on 64-bit macOS, enabling zero-dependency source builds
 * that still load macFUSE 5 dynamically via dlopen() at runtime.
 */
#define FUSE_MAJOR_VERSION 3
#define FUSE_MINOR_VERSION 18
#define FUSE_HOTFIX_VERSION 2
#define FUSE_DARWIN_ENABLE_EXTENSIONS 0

struct fuse;

struct fuse_file_info {
    int32_t flags;
    uint32_t writepage : 1;
    uint32_t direct_io : 1;
    uint32_t keep_cache : 1;
    uint32_t flush : 1;
    uint32_t nonseekable : 1;
    uint32_t flock_release : 1;
    uint32_t cache_readdir : 1;
    uint32_t noflush : 1;
    uint32_t parallel_direct_writes : 1;
    uint32_t padding : 23;
    uint32_t padding2 : 32;
    uint32_t padding3 : 32;
    uint64_t fh;
    uint64_t lock_owner;
    uint32_t poll_events;
    int32_t backing_id;
    uint64_t compat_flags;
    uint64_t reserved[2];
};

enum fuse_readdir_flags { FUSE_READDIR_DEFAULTS = 0 };
enum fuse_fill_dir_flags { FUSE_FILL_DIR_DEFAULTS = 0 };

typedef int (*fuse_fill_dir_t)(
    void *buf,
    const char *name,
    const struct stat *stbuf,
    off_t off,
    enum fuse_fill_dir_flags flags
);

struct fuse_args {
    int argc;
    char **argv;
    int allocated;
};

struct libfuse_version {
    uint32_t major;
    uint32_t minor;
    uint32_t hotfix;
    uint32_t darwin_extensions_enabled : 1;
    uint32_t padding : 31;
};

struct fuse_context {
    struct fuse *fuse;
    uint32_t uid;
    uint32_t gid;
    int32_t pid;
    void *private_data;
    uint32_t umask;
};

struct fuse_operations {
    int (*getattr)(const char *, struct stat *, struct fuse_file_info *);                /* 0 */
    void *_slot1;
    void *_slot2;
    void *_slot3;
    int (*mkdir)(const char *, mode_t);                                                  /* 4 */
    int (*unlink)(const char *);                                                         /* 5 */
    int (*rmdir)(const char *);                                                          /* 6 */
    void *_slot7;
    int (*rename)(const char *, const char *, unsigned int);                             /* 8 */
    void *_slot9;
    int (*chmod)(const char *, mode_t, struct fuse_file_info *);                         /* 10 */
    int (*chown)(const char *, uid_t, gid_t, struct fuse_file_info *);                   /* 11 */
    int (*truncate)(const char *, off_t, struct fuse_file_info *);                       /* 12 */
    int (*open)(const char *, struct fuse_file_info *);                                  /* 13 */
    int (*read)(const char *, char *, size_t, off_t, struct fuse_file_info *);           /* 14 */
    int (*write)(const char *, const char *, size_t, off_t, struct fuse_file_info *);    /* 15 */
    int (*statfs)(const char *, struct statvfs *);                                       /* 16 */
    int (*flush)(const char *, struct fuse_file_info *);                                 /* 17 */
    int (*release)(const char *, struct fuse_file_info *);                               /* 18 */
    int (*fsync)(const char *, int, struct fuse_file_info *);                            /* 19 */
    void *_slot20;
    void *_slot21;
    void *_slot22;
    void *_slot23;
    void *_slot24;
    int (*readdir)(const char *, void *, fuse_fill_dir_t, off_t, struct fuse_file_info *, enum fuse_readdir_flags); /* 25 */
    void *_slot26;
    void *_slot27;
    void *_slot28;
    void *_slot29;
    void *_slot30;
    int (*create)(const char *, mode_t, struct fuse_file_info *);                        /* 31 */
    void *_slot32;
    int (*utimens)(const char *, const struct timespec[2], struct fuse_file_info *);     /* 33 */
    void *_tail[13];                                                                     /* 34..46 */
};

#endif /* HAVE_MACFUSE3_HEADERS */

_Static_assert(sizeof(struct fuse_args) == 24, "fuse_args ABI mismatch");
_Static_assert(sizeof(struct libfuse_version) == 16, "libfuse_version ABI mismatch");
_Static_assert(sizeof(struct fuse_context) == 40, "fuse_context ABI mismatch");
_Static_assert(offsetof(struct fuse_context, private_data) == 24, "fuse_context.private_data ABI mismatch");
_Static_assert(sizeof(struct fuse_file_info) == 64, "fuse_file_info ABI mismatch");
_Static_assert(offsetof(struct fuse_file_info, flags) == 0, "fuse_file_info.flags ABI mismatch");
_Static_assert(offsetof(struct fuse_file_info, fh) == 16, "fuse_file_info.fh ABI mismatch");
_Static_assert(sizeof(struct fuse_operations) == 376, "fuse_operations ABI mismatch");
_Static_assert(offsetof(struct fuse_operations, getattr) == 0 * sizeof(void *), "getattr slot mismatch");
_Static_assert(offsetof(struct fuse_operations, mkdir) == 4 * sizeof(void *), "mkdir slot mismatch");
_Static_assert(offsetof(struct fuse_operations, readdir) == 25 * sizeof(void *), "readdir slot mismatch");
_Static_assert(offsetof(struct fuse_operations, create) == 31 * sizeof(void *), "create slot mismatch");
_Static_assert(offsetof(struct fuse_operations, utimens) == 33 * sizeof(void *), "utimens slot mismatch");

typedef struct fuse *(*fn_fuse_new_31)(
    struct fuse_args *args,
    const struct fuse_operations *op,
    size_t op_size,
    struct libfuse_version *version,
    void *user_data
);
typedef int (*fn_fuse_mount)(struct fuse *f, const char *mountpoint);
typedef int (*fn_fuse_loop)(struct fuse *f);
typedef void (*fn_fuse_exit)(struct fuse *f);
typedef void (*fn_fuse_unmount)(struct fuse *f);
typedef void (*fn_fuse_destroy)(struct fuse *f);
typedef struct fuse_context *(*fn_fuse_get_context)(void);

struct MacFuse3Session {
    void *dl;
    struct fuse *fuse;
    MacUdfFuseCallbacks cb;
    fn_fuse_mount p_mount;
    fn_fuse_loop p_loop;
    fn_fuse_exit p_exit;
    fn_fuse_unmount p_unmount;
    fn_fuse_destroy p_destroy;
    fn_fuse_get_context p_get_context;
    int mounted;
};

static fn_fuse_get_context g_get_context = NULL;

static MacUdfFuseCallbacks *get_cb(void) {
    if (!g_get_context) return NULL;
    struct fuse_context *fc = g_get_context();
    if (!fc) return NULL;
    return (MacUdfFuseCallbacks *)fc->private_data;
}

static void fill_posix_stat(const MacUdfStat *in, struct stat *st) {
    memset(st, 0, sizeof(*st));
    st->st_ino = (ino_t)in->ino;
    st->st_mode = (mode_t)in->mode;
    st->st_nlink = (nlink_t)in->nlink;
    st->st_uid = getuid();
    st->st_gid = getgid();
    st->st_size = (off_t)in->size;
    st->st_blksize = 2048;
    st->st_blocks = (blkcnt_t)((in->size + 511) / 512);
    st->st_atimespec.tv_sec = (time_t)in->atime_sec;
    st->st_mtimespec.tv_sec = (time_t)in->mtime_sec;
    st->st_ctimespec.tv_sec = (time_t)in->ctime_sec;
}

static int op_getattr(const char *path, struct stat *st, struct fuse_file_info *fi) {
    (void)fi;
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->getattr) return -EIO;
    MacUdfStat ms;
    memset(&ms, 0, sizeof(ms));
    int rc = cb->getattr(cb->ctx, path, &ms);
    if (rc != 0) return rc;
    fill_posix_stat(&ms, st);
    return 0;
}

typedef struct DirFillWrap {
    void *buf;
    fuse_fill_dir_t filler;
} DirFillWrap;

static int dir_emit_bridge(void *emit_ctx, const char *name, const MacUdfStat *st) {
    DirFillWrap *w = (DirFillWrap *)emit_ctx;
    struct stat pst;
    fill_posix_stat(st, &pst);
    return w->filler(w->buf, name, &pst, 0, (enum fuse_fill_dir_flags)0);
}

static int op_readdir(
    const char *path,
    void *buf,
    fuse_fill_dir_t filler,
    off_t offset,
    struct fuse_file_info *fi,
    enum fuse_readdir_flags flags
) {
    (void)offset;
    (void)fi;
    (void)flags;
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->readdir) return -EIO;
    filler(buf, ".", NULL, 0, (enum fuse_fill_dir_flags)0);
    filler(buf, "..", NULL, 0, (enum fuse_fill_dir_flags)0);
    DirFillWrap wrap = { buf, filler };
    return cb->readdir(cb->ctx, path, dir_emit_bridge, &wrap);
}

static int op_open(const char *path, struct fuse_file_info *fi) {
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->getattr) return -EIO;
    MacUdfStat ms;
    int rc = cb->getattr(cb->ctx, path, &ms);
    if (rc != 0) return rc;
    if (fi) {
        fi->fh = 0;
        if ((fi->flags & O_ACCMODE) != O_RDONLY && cb->open_write) {
            if (cb->open_write(cb->ctx, path) > 0) {
                fi->fh = 1;
            }
        }
    }
    return 0;
}

static int op_read(const char *path, char *buf, size_t size, off_t offset, struct fuse_file_info *fi) {
    (void)fi;
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->read) return -EIO;
    return cb->read(cb->ctx, path, (uint8_t *)buf, size, (int64_t)offset);
}

static int op_write(const char *path, const char *buf, size_t size, off_t offset, struct fuse_file_info *fi) {
    (void)fi;
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->write) return -EIO;
    return cb->write(cb->ctx, path, (const uint8_t *)buf, size, (int64_t)offset);
}

static int op_create(const char *path, mode_t mode, struct fuse_file_info *fi) {
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->create) return -EIO;
    int rc = cb->create(cb->ctx, path, (uint32_t)mode);
    if (rc != 0) return rc;
    if (fi) {
        fi->fh = 0;
        if (cb->open_write && cb->open_write(cb->ctx, path) > 0) {
            fi->fh = 1;
        }
    }
    return 0;
}

static int op_mkdir(const char *path, mode_t mode) {
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->mkdir) return -EIO;
    return cb->mkdir(cb->ctx, path, (uint32_t)mode);
}

static int op_unlink(const char *path) {
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->unlink) return -EIO;
    return cb->unlink(cb->ctx, path);
}

static int op_rmdir(const char *path) {
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->rmdir) return -EIO;
    return cb->rmdir(cb->ctx, path);
}

static int op_rename(const char *from, const char *to, unsigned int flags) {
    if (flags != 0) {
        return -EINVAL;
    }
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->rename) return -EIO;
    return cb->rename(cb->ctx, from, to);
}

static int op_truncate(const char *path, off_t size, struct fuse_file_info *fi) {
    (void)fi;
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->truncate) return -EIO;
    return cb->truncate(cb->ctx, path, (int64_t)size);
}

static int op_utimens(const char *path, const struct timespec tv[2], struct fuse_file_info *fi) {
    (void)fi;
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->utimens) return 0;
    int64_t mtime;
    if (tv == NULL) {
        mtime = (int64_t)time(NULL);
    } else if (tv[1].tv_nsec == UTIME_OMIT) {
        return 0;
    } else if (tv[1].tv_nsec == UTIME_NOW) {
        mtime = (int64_t)time(NULL);
    } else {
        mtime = (int64_t)tv[1].tv_sec;
    }
    return cb->utimens(cb->ctx, path, mtime);
}

static int op_chmod(const char *path, mode_t mode, struct fuse_file_info *fi) {
    (void)path; (void)mode; (void)fi;
    return 0;
}

static int op_chown(const char *path, uid_t uid, gid_t gid, struct fuse_file_info *fi) {
    (void)path; (void)uid; (void)gid; (void)fi;
    return 0;
}

static int op_statfs(const char *path, struct statvfs *st) {
    (void)path;
    MacUdfFuseCallbacks *cb = get_cb();
    if (!cb || !cb->statfs) return -EIO;
    MacUdfStatFs sf;
    memset(&sf, 0, sizeof(sf));
    int rc = cb->statfs(cb->ctx, &sf);
    if (rc != 0) return rc;
    memset(st, 0, sizeof(*st));
    st->f_bsize = sf.block_size;
    st->f_frsize = sf.block_size;
    st->f_blocks = (fsblkcnt_t)sf.total_blocks;
    st->f_bfree = (fsblkcnt_t)sf.free_blocks;
    st->f_bavail = (fsblkcnt_t)sf.avail_blocks;
    st->f_files = (fsfilcnt_t)sf.total_files;
    st->f_ffree = (fsfilcnt_t)sf.free_files;
    st->f_favail = (fsfilcnt_t)sf.free_files;
    st->f_namemax = 255;
    return 0;
}

static int op_flush(const char *path, struct fuse_file_info *fi) {
    (void)path; (void)fi;
    return 0;
}

static int op_release(const char *path, struct fuse_file_info *fi) {
    (void)path;
    MacUdfFuseCallbacks *cb = get_cb();
    if (fi && fi->fh == 1) {
        fi->fh = 0;
        if (cb && cb->release_write) {
            cb->release_write(cb->ctx);
        }
    }
    return 0;
}

static int op_fsync(const char *path, int datasync, struct fuse_file_info *fi) {
    (void)path; (void)datasync; (void)fi;
    return 0;
}

static void *open_libfuse3(void) {
    static const char *paths[] = {
        "/usr/local/lib/libfuse3.4.dylib",
        "/usr/local/lib/libfuse3.dylib",
        "/opt/homebrew/lib/libfuse3.dylib",
        NULL
    };
    for (int i = 0; paths[i] != NULL; i++) {
        void *h = dlopen(paths[i], RTLD_NOW | RTLD_LOCAL);
        if (h) return h;
    }
    return NULL;
}

int32_t macudf_fuse3_is_available(void) {
    void *h = open_libfuse3();
    if (!h) return 0;
    void *sym = dlsym(h, "_fuse_new_31");
    dlclose(h);
    return sym != NULL ? 1 : 0;
}

MacFuse3Session *macudf_fuse3_mount(
    const char *mountpoint,
    const char *volname,
    int32_t use_fskit_backend,
    int32_t use_local_mode,
    const MacUdfFuseCallbacks *callbacks,
    char *err_msg,
    size_t err_msg_len
) {
    if (err_msg && err_msg_len > 0) err_msg[0] = '\0';
    if (!mountpoint || !callbacks) {
        if (err_msg) snprintf(err_msg, err_msg_len, "invalid mountpoint or callbacks");
        return NULL;
    }

    void *dl = open_libfuse3();
    if (!dl) {
        if (err_msg) snprintf(err_msg, err_msg_len, "macFUSE 5 libfuse3.dylib not found");
        return NULL;
    }

    fn_fuse_new_31 p_new = (fn_fuse_new_31)dlsym(dl, "_fuse_new_31");
    fn_fuse_mount p_mount = (fn_fuse_mount)dlsym(dl, "fuse_mount");
    fn_fuse_loop p_loop = (fn_fuse_loop)dlsym(dl, "fuse_loop");
    fn_fuse_exit p_exit = (fn_fuse_exit)dlsym(dl, "fuse_exit");
    fn_fuse_unmount p_unmount = (fn_fuse_unmount)dlsym(dl, "fuse_unmount");
    fn_fuse_destroy p_destroy = (fn_fuse_destroy)dlsym(dl, "fuse_destroy");
    fn_fuse_get_context p_get_context = (fn_fuse_get_context)dlsym(dl, "fuse_get_context");

    if (!p_new || !p_mount || !p_loop || !p_exit || !p_unmount || !p_destroy || !p_get_context) {
        if (err_msg) snprintf(err_msg, err_msg_len, "libfuse3 missing required macFUSE 5 symbols");
        dlclose(dl);
        return NULL;
    }

    MacFuse3Session *sess = (MacFuse3Session *)calloc(1, sizeof(MacFuse3Session));
    if (!sess) {
        dlclose(dl);
        return NULL;
    }
    sess->dl = dl;
    sess->cb = *callbacks;
    sess->p_mount = p_mount;
    sess->p_loop = p_loop;
    sess->p_exit = p_exit;
    sess->p_unmount = p_unmount;
    sess->p_destroy = p_destroy;
    sess->p_get_context = p_get_context;
    g_get_context = p_get_context;

    char opt_buf[512];
    const char *vname = (volname && volname[0]) ? volname : "MacUDF";
    if (use_fskit_backend && use_local_mode) {
        /* macFUSE 5.5+ local FSKit backend: surfaces as a native local ejectable volume in Finder's Locations sidebar */
        snprintf(opt_buf, sizeof(opt_buf), "backend=fskit,local,volname=%s,fsname=macudf", vname);
    } else if (use_fskit_backend) {
        /* Standard FSKit backend mounts directly via macfuse.appex without spawning hdiutil dmg helpers */
        snprintf(opt_buf, sizeof(opt_buf), "backend=fskit,volname=%s,fsname=macudf", vname);
    } else {
        snprintf(opt_buf, sizeof(opt_buf), "volname=%s,fsname=macudf", vname);
    }

    char *argv[] = { "macudf", "-o", opt_buf, NULL };
    struct fuse_args args = { 3, argv, 0 };

    struct fuse_operations ops;
    memset(&ops, 0, sizeof(ops));
    ops.getattr = op_getattr;
    ops.readdir = op_readdir;
    ops.open = op_open;
    ops.read = op_read;
    ops.write = op_write;
    ops.create = op_create;
    ops.mkdir = op_mkdir;
    ops.unlink = op_unlink;
    ops.rmdir = op_rmdir;
    ops.rename = op_rename;
    ops.truncate = op_truncate;
    ops.utimens = op_utimens;
    ops.chmod = op_chmod;
    ops.chown = op_chown;
    ops.statfs = op_statfs;
    ops.flush = op_flush;
    ops.release = op_release;
    ops.fsync = op_fsync;

    struct libfuse_version ver = {
        .major = FUSE_MAJOR_VERSION,
        .minor = FUSE_MINOR_VERSION,
        .hotfix = FUSE_HOTFIX_VERSION,
        .darwin_extensions_enabled = FUSE_DARWIN_ENABLE_EXTENSIONS,
        .padding = 0
    };

    sess->fuse = p_new(&args, &ops, sizeof(ops), &ver, &sess->cb);
    if (!sess->fuse) {
        if (err_msg) snprintf(err_msg, err_msg_len, "fuse_new_31 failed (check options: %s)", opt_buf);
        dlclose(dl);
        free(sess);
        return NULL;
    }

    if (p_mount(sess->fuse, mountpoint) != 0) {
        if (err_msg) {
            snprintf(
                err_msg,
                err_msg_len,
                "fuse_mount(backend=fskit) failed on %s (enable macFUSE in System Settings -> Login Items & Extensions -> File System Extensions, or use NFS fallback)",
                mountpoint
            );
        }
        p_destroy(sess->fuse);
        dlclose(dl);
        free(sess);
        return NULL;
    }

    sess->mounted = 1;
    return sess;
}

int32_t macudf_fuse3_run_loop(MacFuse3Session *session) {
    if (!session || !session->fuse) return -1;
    return (int32_t)session->p_loop(session->fuse);
}

void macudf_fuse3_stop(MacFuse3Session *session) {
    if (!session || !session->fuse || !session->p_exit) return;
    session->p_exit(session->fuse);
}

void macudf_fuse3_destroy(MacFuse3Session *session) {
    if (!session) return;
    if (session->fuse) {
        if (session->mounted) {
            if (session->p_unmount) {
                session->p_unmount(session->fuse);
            }
            session->mounted = 0;
        }
        if (session->p_destroy) {
            session->p_destroy(session->fuse);
        }
        session->fuse = NULL;
    }
    if (session->dl) {
        dlclose(session->dl);
        session->dl = NULL;
    }
    free(session);
}
