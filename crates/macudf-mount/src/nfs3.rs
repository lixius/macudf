//! Zero-dependency pure-Rust embedded NFSv3 + MOUNTv3 TCP loopback server (RFC 5531 + RFC 1813).
//!
//! Serves both MOUNTv3 (program 100005) and NFSv3 (program 100003) on a single loopback TCP port
//! so macOS `mount_nfs -o vers=3,tcp,port=P,mountport=P,nolocks,noac,soft,intr` mounts cleanly
//! with ZERO external FUSE drivers, ZERO kernel extensions, and ZERO SIP changes.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use macudf_mmc::OpticalDevice;
use macudf_vfs::{OverlayFs, ROOT_INO, VAttr, VFileType, VfsError};

use crate::error::{MountError, Result};

const MAX_RPC_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_NFS_CONNS: usize = 32;
const IDLE_CONN_TIMEOUT: Duration = Duration::from_secs(60);
const RECORD_READ_TIMEOUT: Duration = Duration::from_secs(10);

const RPC_CALL: u32 = 0;
const RPC_REPLY: u32 = 1;
const MSG_ACCEPTED: u32 = 0;
const SUCCESS: u32 = 0;
const PROG_UNAVAIL: u32 = 1;
const PROC_UNAVAIL: u32 = 3;
const GARBAGE_ARGS: u32 = 4;

const PROG_NFS: u32 = 100_003;
const PROG_MOUNT: u32 = 100_005;

const WRITE_VERF: [u8; 8] = *b"MUDFV002";

// NFSv3 status codes
const NFS3_OK: u32 = 0;
const NFS3ERR_NOENT: u32 = 2;
const NFS3ERR_IO: u32 = 5;
const NFS3ERR_ACCES: u32 = 13;
const NFS3ERR_EXIST: u32 = 17;
const NFS3ERR_NOTDIR: u32 = 20;
const NFS3ERR_ISDIR: u32 = 21;
const NFS3ERR_INVAL: u32 = 22;
const NFS3ERR_NOSPC: u32 = 28;
const NFS3ERR_ROFS: u32 = 30;
const NFS3ERR_NAMETOOLONG: u32 = 63;
const NFS3ERR_NOTEMPTY: u32 = 66;
const NFS3ERR_STALE: u32 = 70;
const NFS3ERR_JUKEBOX: u32 = 10008;

/// Per-mount security state: random 64-bit file-handle secret + optional one-shot export token.
/// Keeps non-root macOS `/sbin/mount_nfs` working cleanly while blocking unauthorized local
/// loopback clients from guessing file handles or calling `MNT` after the kernel mount completes.
struct NfsAuthState {
    fh_secret: [u8; 8],
    export_path: Option<String>,
    one_shot_mnt: bool,
    mnt_consumed: AtomicBool,
}

fn random_bytes_16() -> [u8; 16] {
    let mut out = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut out).is_ok() {
            return out;
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let mixed = nanos ^ (pid << 64) ^ 0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C834;
    out.copy_from_slice(&mixed.to_le_bytes());
    out
}

fn hex_encode_8(bytes: &[u8; 8]) -> String {
    let mut s = String::with_capacity(16);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn vfs_err_to_nfs3(e: &VfsError) -> u32 {
    match e {
        VfsError::NotFound => NFS3ERR_NOENT,
        VfsError::AlreadyExists => NFS3ERR_EXIST,
        VfsError::NotADirectory => NFS3ERR_NOTDIR,
        VfsError::IsADirectory => NFS3ERR_ISDIR,
        VfsError::DirectoryNotEmpty => NFS3ERR_NOTEMPTY,
        VfsError::InvalidInput(_) => NFS3ERR_INVAL,
        VfsError::NameTooLong => NFS3ERR_NAMETOOLONG,
        VfsError::PermissionDenied => NFS3ERR_ACCES,
        VfsError::ReadOnly => NFS3ERR_ROFS,
        VfsError::NoSpace => NFS3ERR_NOSPC,
        VfsError::Busy => NFS3ERR_JUKEBOX,
        VfsError::Io(_) | VfsError::Udf(_) => NFS3ERR_IO,
    }
}

struct XdrReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> XdrReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_u32(&mut self) -> Option<u32> {
        if self.pos + 4 > self.buf.len() {
            return None;
        }
        let v = u32::from_be_bytes(self.buf[self.pos..self.pos + 4].try_into().ok()?);
        self.pos += 4;
        Some(v)
    }

    fn read_u64(&mut self) -> Option<u64> {
        if self.pos + 8 > self.buf.len() {
            return None;
        }
        let v = u64::from_be_bytes(self.buf[self.pos..self.pos + 8].try_into().ok()?);
        self.pos += 8;
        Some(v)
    }

    fn read_opaque(&mut self) -> Option<&'a [u8]> {
        let len = self.read_u32()? as usize;
        let padded = (len + 3) & !3;
        if self.pos + padded > self.buf.len() {
            return None;
        }
        let slice = &self.buf[self.pos..self.pos + len];
        self.pos += padded;
        Some(slice)
    }

    fn read_string(&mut self) -> Option<String> {
        let bytes = self.read_opaque()?;
        Some(String::from_utf8_lossy(bytes).into_owned())
    }

    fn read_fh(&mut self, fh_secret: &[u8; 8]) -> Option<u64> {
        let bytes = self.read_opaque()?;
        if bytes.len() != 16 || &bytes[0..8] != fh_secret {
            return None;
        }
        Some(u64::from_be_bytes(bytes[8..16].try_into().ok()?))
    }

    fn skip_opaque(&mut self) -> Option<()> {
        let _ = self.read_opaque()?;
        Some(())
    }

    fn skip_bytes(&mut self, n: usize) -> Option<()> {
        let padded = (n + 3) & !3;
        if self.pos + padded > self.buf.len() {
            return None;
        }
        self.pos += padded;
        Some(())
    }
}

struct XdrWriter {
    buf: Vec<u8>,
}

impl XdrWriter {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256),
        }
    }

    fn write_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn write_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn write_bool(&mut self, v: bool) {
        self.write_u32(if v { 1 } else { 0 });
    }

    fn write_opaque(&mut self, data: &[u8]) {
        self.write_u32(data.len() as u32);
        self.buf.extend_from_slice(data);
        let pad = (4 - (data.len() % 4)) % 4;
        for _ in 0..pad {
            self.buf.push(0);
        }
    }

    fn write_fixed(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
        let pad = (4 - (data.len() % 4)) % 4;
        for _ in 0..pad {
            self.buf.push(0);
        }
    }

    fn write_fh(&mut self, fh_secret: &[u8; 8], ino: u64) {
        let mut fh = [0u8; 16];
        fh[0..8].copy_from_slice(fh_secret);
        fh[8..16].copy_from_slice(&ino.to_be_bytes());
        self.write_opaque(&fh);
    }

    fn write_fattr3(&mut self, attr: &VAttr, uid: u32, gid: u32) {
        let ftype = match attr.kind {
            VFileType::RegularFile => 1u32, // NF3REG
            VFileType::Directory => 2u32,   // NF3DIR
        };
        self.write_u32(ftype);
        self.write_u32(attr.mode & 0o7777);
        self.write_u32(attr.nlink);
        self.write_u32(uid);
        self.write_u32(gid);
        self.write_u64(attr.size);
        let used = attr.size.div_ceil(2048) * 2048;
        self.write_u64(used);
        self.write_u32(0); // rdev major
        self.write_u32(0); // rdev minor
        self.write_u64(0x4D41_4355_4446_0001); // fsid
        self.write_u64(attr.ino); // fileid
        self.write_u32(attr.atime_sec.max(0) as u32);
        self.write_u32(0);
        self.write_u32(attr.mtime_sec.max(0) as u32);
        self.write_u32(0);
        self.write_u32(attr.ctime_sec.max(0) as u32);
        self.write_u32(0);
    }

    fn write_post_op_attr(&mut self, attr: Option<&VAttr>, uid: u32, gid: u32) {
        match attr {
            Some(a) => {
                self.write_bool(true);
                self.write_fattr3(a, uid, gid);
            }
            None => self.write_bool(false),
        }
    }

    fn write_wcc_data(&mut self, post: Option<&VAttr>, uid: u32, gid: u32) {
        self.write_bool(false); // pre_op_attr omitted
        self.write_post_op_attr(post, uid, gid);
    }
}

/// Parse NFSv3 `sattr3` (returns `(Option<size>, Option<mtime_sec>)`).
fn parse_sattr3(r: &mut XdrReader<'_>) -> Option<(Option<u64>, Option<i64>)> {
    // mode
    if r.read_u32()? != 0 {
        let _ = r.read_u32()?;
    }
    // uid
    if r.read_u32()? != 0 {
        let _ = r.read_u32()?;
    }
    // gid
    if r.read_u32()? != 0 {
        let _ = r.read_u32()?;
    }
    // size
    let size = if r.read_u32()? != 0 {
        Some(r.read_u64()?)
    } else {
        None
    };
    // atime: 0 = DONT_CHANGE, 1 = SET_TO_SERVER_TIME, 2 = SET_TO_CLIENT_TIME
    let atime_how = r.read_u32()?;
    if atime_how == 2 {
        let _ = r.read_u32()?;
        let _ = r.read_u32()?;
    }
    // mtime
    let mtime_how = r.read_u32()?;
    let mtime = match mtime_how {
        1 => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            Some(now)
        }
        2 => {
            let sec = r.read_u32()? as i64;
            let _nsec = r.read_u32()?;
            Some(sec)
        }
        _ => None,
    };
    Some((size, mtime))
}

enum RpcReadOutcome {
    Message(Vec<u8>),
    IdleTimeout,
    Eof,
}

fn read_exact_with_deadline(
    stream: &mut TcpStream,
    mut dst: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    while !dst.is_empty() {
        if stop.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "NFS server stopping",
            ));
        }
        match stream.read(dst) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "EOF mid-RPC record",
                ));
            }
            Ok(n) => {
                let tmp = dst;
                dst = &mut tmp[n..];
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "mid-RPC record read timed out",
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_rpc_record(stream: &mut TcpStream, stop: &AtomicBool) -> std::io::Result<RpcReadOutcome> {
    let mut msg = Vec::new();
    let mut record_deadline: Option<Instant> = None;
    let mut chunk_buf = [0u8; 65_536];

    loop {
        let mut hdr = [0u8; 4];
        // Read first byte separately when idle so a 500ms poll timeout between records never
        // desynchronizes TCP framing, while mid-record reads tolerate up to RECORD_READ_TIMEOUT (10s).
        if msg.is_empty() {
            match stream.read(&mut hdr[0..1]) {
                Ok(0) => return Ok(RpcReadOutcome::Eof),
                Ok(1) => {
                    let dl = Instant::now() + RECORD_READ_TIMEOUT;
                    record_deadline = Some(dl);
                    read_exact_with_deadline(stream, &mut hdr[1..4], dl, stop)?;
                }
                Ok(_) => unreachable!(),
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    return Ok(RpcReadOutcome::IdleTimeout);
                }
                Err(e) => return Err(e),
            }
        } else {
            let dl = record_deadline.unwrap_or_else(|| Instant::now() + RECORD_READ_TIMEOUT);
            read_exact_with_deadline(stream, &mut hdr, dl, stop)?;
        }

        let word = u32::from_be_bytes(hdr);
        let last_frag = (word & 0x8000_0000) != 0;
        let len = (word & 0x7FFF_FFFF) as usize;
        if len > MAX_RPC_MESSAGE_BYTES || msg.len().saturating_add(len) > MAX_RPC_MESSAGE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "RPC message exceeds 8 MiB limit",
            ));
        }

        // Read fragment incrementally in <= 64 KiB chunks so memory is allocated only for bytes
        // that actually arrive (blocking 8 MiB pre-allocation DoS from header-only clients).
        let dl = record_deadline.unwrap_or_else(|| Instant::now() + RECORD_READ_TIMEOUT);
        let mut remaining = len;
        while remaining > 0 {
            let want = remaining.min(chunk_buf.len());
            read_exact_with_deadline(stream, &mut chunk_buf[..want], dl, stop)?;
            msg.extend_from_slice(&chunk_buf[..want]);
            remaining -= want;
        }
        if last_frag {
            return Ok(RpcReadOutcome::Message(msg));
        }
    }
}

fn write_rpc_record(stream: &mut TcpStream, payload: &[u8]) -> std::io::Result<()> {
    let hdr = 0x8000_0000u32 | (payload.len() as u32);
    stream.write_all(&hdr.to_be_bytes())?;
    stream.write_all(payload)?;
    stream.flush()
}

fn write_rpc_reply_header(w: &mut XdrWriter, xid: u32, accept_stat: u32) {
    w.write_u32(xid);
    w.write_u32(RPC_REPLY);
    w.write_u32(MSG_ACCEPTED);
    w.write_u32(0); // AUTH_NONE verifier flavor
    w.write_u32(0); // verifier len
    w.write_u32(accept_stat);
}

fn handle_mount_proc(
    proc_num: u32,
    r: &mut XdrReader<'_>,
    w: &mut XdrWriter,
    auth: &NfsAuthState,
) -> bool {
    match proc_num {
        0 => true, // NULL
        1 => {
            // MNT
            let dirpath = r.read_string().unwrap_or_default();
            if let Some(ref expected) = auth.export_path {
                if dirpath != *expected {
                    w.write_u32(NFS3ERR_ACCES);
                    return true;
                }
            }
            if auth.one_shot_mnt && auth.mnt_consumed.swap(true, Ordering::SeqCst) {
                w.write_u32(NFS3ERR_ACCES);
                return true;
            }
            w.write_u32(NFS3_OK); // MNT3_OK
            w.write_fh(&auth.fh_secret, ROOT_INO);
            w.write_u32(2); // auth_flavors count: AUTH_NONE (0), AUTH_SYS (1)
            w.write_u32(0);
            w.write_u32(1);
            true
        }
        3 | 4 => true, // UMNT / UMNTALL
        5 => {
            // EXPORT: never disclose secret export path tokens
            if auth.export_path.is_some() {
                w.write_bool(false);
            } else {
                w.write_bool(true);
                w.write_opaque(b"/");
                w.write_bool(false); // no group restrictions
                w.write_bool(false); // end of list
            }
            true
        }
        _ => false,
    }
}

enum NfsProcOutcome {
    Ok,
    GarbageArgs,
    ProcUnavail,
}

fn handle_nfs_proc<D: OpticalDevice>(
    fs: &Arc<Mutex<OverlayFs<D>>>,
    proc_num: u32,
    r: &mut XdrReader<'_>,
    w: &mut XdrWriter,
    uid: u32,
    gid: u32,
    fh_secret: &[u8; 8],
) -> NfsProcOutcome {
    match proc_num {
        0 => NfsProcOutcome::Ok, // NULL
        1 => {
            // GETATTR
            let Some(ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                return NfsProcOutcome::Ok;
            };
            let Ok(guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                return NfsProcOutcome::Ok;
            };
            match guard.getattr(ino) {
                Ok(attr) => {
                    w.write_u32(NFS3_OK);
                    w.write_fattr3(&attr, uid, gid);
                }
                Err(e) => w.write_u32(vfs_err_to_nfs3(&e)),
            }
            NfsProcOutcome::Ok
        }
        2 => {
            // SETATTR
            let Some(ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Some((size, mtime)) = parse_sattr3(r) else {
                return NfsProcOutcome::GarbageArgs;
            };
            // guard (sattrguard3)
            if r.read_u32().unwrap_or(0) != 0 {
                let _ = r.read_u32();
                let _ = r.read_u32();
            }
            let Ok(mut guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            match guard.setattr(ino, size, mtime) {
                Ok(attr) => {
                    w.write_u32(NFS3_OK);
                    w.write_wcc_data(Some(&attr), uid, gid);
                }
                Err(e) => {
                    let post = guard.getattr(ino).ok();
                    w.write_u32(vfs_err_to_nfs3(&e));
                    w.write_wcc_data(post.as_ref(), uid, gid);
                }
            }
            NfsProcOutcome::Ok
        }
        3 => {
            // LOOKUP
            let Some(dir_ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Some(name) = r.read_string() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let Ok(guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let dir_attr = guard.getattr(dir_ino).ok();
            match guard.lookup(dir_ino, &name) {
                Ok(attr) => {
                    w.write_u32(NFS3_OK);
                    w.write_fh(fh_secret, attr.ino);
                    w.write_post_op_attr(Some(&attr), uid, gid);
                    w.write_post_op_attr(dir_attr.as_ref(), uid, gid);
                }
                Err(e) => {
                    w.write_u32(vfs_err_to_nfs3(&e));
                    w.write_post_op_attr(dir_attr.as_ref(), uid, gid);
                }
            }
            NfsProcOutcome::Ok
        }
        4 => {
            // ACCESS
            let Some(ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let req = r.read_u32().unwrap_or(0x3F);
            let Ok(guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            match guard.getattr(ino) {
                Ok(attr) => {
                    let allowed = if guard.is_read_only() || guard.is_draining() {
                        req & (0x01 | 0x02 | 0x20) // READ | LOOKUP | EXECUTE
                    } else {
                        req & 0x3F
                    };
                    w.write_u32(NFS3_OK);
                    w.write_post_op_attr(Some(&attr), uid, gid);
                    w.write_u32(allowed);
                }
                Err(e) => {
                    w.write_u32(vfs_err_to_nfs3(&e));
                    w.write_post_op_attr(None, uid, gid);
                }
            }
            NfsProcOutcome::Ok
        }
        6 => {
            // READ
            let Some(ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Some(offset) = r.read_u64() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let Some(count) = r.read_u32() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let Ok(mut guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            match guard.read(ino, offset, (count as usize).min(1024 * 1024)) {
                Ok(bytes) => {
                    let attr = guard.getattr(ino).ok();
                    let file_size = attr.map(|a| a.size).unwrap_or(0);
                    let eof = offset.saturating_add(bytes.len() as u64) >= file_size;
                    w.write_u32(NFS3_OK);
                    w.write_post_op_attr(attr.as_ref(), uid, gid);
                    w.write_u32(bytes.len() as u32);
                    w.write_bool(eof);
                    w.write_opaque(&bytes);
                }
                Err(e) => {
                    let attr = guard.getattr(ino).ok();
                    w.write_u32(vfs_err_to_nfs3(&e));
                    w.write_post_op_attr(attr.as_ref(), uid, gid);
                }
            }
            NfsProcOutcome::Ok
        }
        7 => {
            // WRITE
            let Some(ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Some(offset) = r.read_u64() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let Some(_count) = r.read_u32() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let Some(_stable) = r.read_u32() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let Some(data) = r.read_opaque() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let Ok(mut guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            match guard.write(ino, offset, data) {
                Ok(written) => {
                    let post = guard.getattr(ino).ok();
                    w.write_u32(NFS3_OK);
                    w.write_wcc_data(post.as_ref(), uid, gid);
                    w.write_u32(written as u32);
                    w.write_u32(2); // FILE_SYNC
                    w.write_fixed(&WRITE_VERF);
                }
                Err(e) => {
                    let post = guard.getattr(ino).ok();
                    w.write_u32(vfs_err_to_nfs3(&e));
                    w.write_wcc_data(post.as_ref(), uid, gid);
                }
            }
            NfsProcOutcome::Ok
        }
        8 => {
            // CREATE
            let Some(dir_ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Some(name) = r.read_string() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let Some(mode) = r.read_u32() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let sattr = match mode {
                0 | 1 => parse_sattr3(r), // UNCHECKED / GUARDED
                2 => {
                    // EXCLUSIVE: 8-byte createverf3
                    let _ = r.skip_bytes(8);
                    Some((None, None))
                }
                _ => return NfsProcOutcome::GarbageArgs,
            };
            let Some((size_opt, mtime_opt)) = sattr else {
                return NfsProcOutcome::GarbageArgs;
            };

            let Ok(mut guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let res = match guard.create(dir_ino, &name) {
                Ok(attr) => Ok(attr),
                Err(VfsError::AlreadyExists) if mode == 0 => {
                    // UNCHECKED allows opening/truncating existing file
                    guard.lookup(dir_ino, &name)
                }
                Err(e) => Err(e),
            };
            match res {
                Ok(mut attr) => {
                    if size_opt.is_some() || mtime_opt.is_some() {
                        if let Ok(updated) = guard.setattr(attr.ino, size_opt, mtime_opt) {
                            attr = updated;
                        }
                    }
                    let dir_post = guard.getattr(dir_ino).ok();
                    w.write_u32(NFS3_OK);
                    w.write_bool(true);
                    w.write_fh(fh_secret, attr.ino);
                    w.write_post_op_attr(Some(&attr), uid, gid);
                    w.write_wcc_data(dir_post.as_ref(), uid, gid);
                }
                Err(e) => {
                    let dir_post = guard.getattr(dir_ino).ok();
                    w.write_u32(vfs_err_to_nfs3(&e));
                    w.write_wcc_data(dir_post.as_ref(), uid, gid);
                }
            }
            NfsProcOutcome::Ok
        }
        9 => {
            // MKDIR
            let Some(dir_ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Some(name) = r.read_string() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let _ = parse_sattr3(r);
            let Ok(mut guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            match guard.mkdir(dir_ino, &name) {
                Ok(attr) => {
                    let dir_post = guard.getattr(dir_ino).ok();
                    w.write_u32(NFS3_OK);
                    w.write_bool(true);
                    w.write_fh(fh_secret, attr.ino);
                    w.write_post_op_attr(Some(&attr), uid, gid);
                    w.write_wcc_data(dir_post.as_ref(), uid, gid);
                }
                Err(e) => {
                    let dir_post = guard.getattr(dir_ino).ok();
                    w.write_u32(vfs_err_to_nfs3(&e));
                    w.write_wcc_data(dir_post.as_ref(), uid, gid);
                }
            }
            NfsProcOutcome::Ok
        }
        12 => {
            // REMOVE
            let Some(dir_ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Some(name) = r.read_string() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let Ok(mut guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            match guard.unlink(dir_ino, &name) {
                Ok(()) => {
                    let dir_post = guard.getattr(dir_ino).ok();
                    w.write_u32(NFS3_OK);
                    w.write_wcc_data(dir_post.as_ref(), uid, gid);
                }
                Err(e) => {
                    let dir_post = guard.getattr(dir_ino).ok();
                    w.write_u32(vfs_err_to_nfs3(&e));
                    w.write_wcc_data(dir_post.as_ref(), uid, gid);
                }
            }
            NfsProcOutcome::Ok
        }
        13 => {
            // RMDIR
            let Some(dir_ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Some(name) = r.read_string() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let Ok(mut guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            match guard.rmdir(dir_ino, &name) {
                Ok(()) => {
                    let dir_post = guard.getattr(dir_ino).ok();
                    w.write_u32(NFS3_OK);
                    w.write_wcc_data(dir_post.as_ref(), uid, gid);
                }
                Err(e) => {
                    let dir_post = guard.getattr(dir_ino).ok();
                    w.write_u32(vfs_err_to_nfs3(&e));
                    w.write_wcc_data(dir_post.as_ref(), uid, gid);
                }
            }
            NfsProcOutcome::Ok
        }
        14 => {
            // RENAME
            let Some(from_dir) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_wcc_data(None, uid, gid);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Some(from_name) = r.read_string() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let Some(to_dir) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_wcc_data(None, uid, gid);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Some(to_name) = r.read_string() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let Ok(mut guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_wcc_data(None, uid, gid);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let rc = guard.rename(from_dir, &from_name, to_dir, &to_name);
            let from_post = guard.getattr(from_dir).ok();
            let to_post = guard.getattr(to_dir).ok();
            match rc {
                Ok(()) => w.write_u32(NFS3_OK),
                Err(e) => w.write_u32(vfs_err_to_nfs3(&e)),
            }
            w.write_wcc_data(from_post.as_ref(), uid, gid);
            w.write_wcc_data(to_post.as_ref(), uid, gid);
            NfsProcOutcome::Ok
        }
        16 | 17 => {
            // READDIR (16) and READDIRPLUS (17)
            let is_plus = proc_num == 17;
            let Some(dir_ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Some(cookie) = r.read_u64() else {
                return NfsProcOutcome::GarbageArgs;
            };
            let _ = r.skip_bytes(8); // cookieverf
            let max_bytes = if is_plus {
                let _dircount = r.read_u32().unwrap_or(8192);
                r.read_u32().unwrap_or(32768) as usize
            } else {
                r.read_u32().unwrap_or(32768) as usize
            };

            let Ok(guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let dir_attr = match guard.getattr(dir_ino) {
                Ok(a) => a,
                Err(e) => {
                    w.write_u32(vfs_err_to_nfs3(&e));
                    w.write_post_op_attr(None, uid, gid);
                    return NfsProcOutcome::Ok;
                }
            };
            let parent_attr = guard.lookup(dir_ino, "..").unwrap_or(dir_attr);
            let children = match guard.readdir(dir_ino) {
                Ok(list) => list,
                Err(e) => {
                    w.write_u32(vfs_err_to_nfs3(&e));
                    w.write_post_op_attr(Some(&dir_attr), uid, gid);
                    return NfsProcOutcome::Ok;
                }
            };

            let mut all_entries: Vec<(u64, String, VAttr)> = Vec::with_capacity(children.len() + 2);
            all_entries.push((dir_attr.ino, ".".into(), dir_attr));
            all_entries.push((parent_attr.ino, "..".into(), parent_attr));
            all_entries.extend(children);

            w.write_u32(NFS3_OK);
            w.write_post_op_attr(Some(&dir_attr), uid, gid);
            w.write_fixed(&WRITE_VERF);

            let start_idx = cookie as usize;
            let mut eof = true;
            let start_len = w.buf.len();
            let budget = max_bytes.saturating_sub(256).max(512);

            for (idx, (ino, name, attr)) in all_entries.iter().enumerate().skip(start_idx) {
                let est = if is_plus {
                    160 + name.len()
                } else {
                    40 + name.len()
                };
                if w.buf.len() - start_len + est > budget && idx > start_idx {
                    eof = false;
                    break;
                }
                w.write_bool(true); // value_follows
                w.write_u64(*ino);
                w.write_opaque(name.as_bytes());
                w.write_u64((idx + 1) as u64); // next cookie
                if is_plus {
                    w.write_post_op_attr(Some(attr), uid, gid);
                    w.write_bool(true);
                    w.write_fh(fh_secret, *ino);
                }
            }
            w.write_bool(false); // end of entry list
            w.write_bool(eof);
            NfsProcOutcome::Ok
        }
        18 => {
            // FSSTAT
            let Some(ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Ok(guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let attr = guard.getattr(ino).ok();
            let sf = guard.statfs();
            w.write_u32(NFS3_OK);
            w.write_post_op_attr(attr.as_ref(), uid, gid);
            w.write_u64(sf.total_blocks * sf.block_size);
            w.write_u64(sf.free_blocks * sf.block_size);
            w.write_u64(sf.avail_blocks * sf.block_size);
            w.write_u64(sf.total_files);
            w.write_u64(sf.free_files);
            w.write_u64(sf.free_files);
            w.write_u32(0); // invarsec
            NfsProcOutcome::Ok
        }
        19 => {
            // FSINFO
            let Some(ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Ok(guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let attr = guard.getattr(ino).ok();
            w.write_u32(NFS3_OK);
            w.write_post_op_attr(attr.as_ref(), uid, gid);
            w.write_u32(65_536); // rtmax
            w.write_u32(65_536); // rtpref
            w.write_u32(4_096);  // rtmult
            w.write_u32(65_536); // wtmax
            w.write_u32(65_536); // wtpref
            w.write_u32(4_096);  // wtmult
            w.write_u32(8_192);  // dtpref
            w.write_u64(4 * 1024 * 1024 * 1024); // maxfilesize (4 GiB)
            w.write_u32(1); // time_delta.seconds
            w.write_u32(0); // time_delta.nseconds
            w.write_u32(0x0018); // FSF3_HOMOGENEOUS | FSF3_CANSETTIME
            NfsProcOutcome::Ok
        }
        20 => {
            // PATHCONF
            let Some(ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let Ok(guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_post_op_attr(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let attr = guard.getattr(ino).ok();
            w.write_u32(NFS3_OK);
            w.write_post_op_attr(attr.as_ref(), uid, gid);
            w.write_u32(32_767); // linkmax
            w.write_u32(255);    // name_max
            w.write_bool(true);  // no_trunc
            w.write_bool(true);  // chown_restricted
            w.write_bool(false); // case_insensitive
            w.write_bool(true);  // case_preserving
            NfsProcOutcome::Ok
        }
        21 => {
            // COMMIT
            let Some(ino) = r.read_fh(fh_secret) else {
                w.write_u32(NFS3ERR_STALE);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let _offset = r.read_u64();
            let _count = r.read_u32();
            let Ok(guard) = fs.lock() else {
                w.write_u32(NFS3ERR_IO);
                w.write_wcc_data(None, uid, gid);
                return NfsProcOutcome::Ok;
            };
            let post = guard.getattr(ino).ok();
            w.write_u32(NFS3_OK);
            w.write_wcc_data(post.as_ref(), uid, gid);
            w.write_fixed(&WRITE_VERF);
            NfsProcOutcome::Ok
        }
        _ => NfsProcOutcome::ProcUnavail,
    }
}

fn current_uid_gid() -> (u32, u32) {
    unsafe extern "C" {
        fn getuid() -> u32;
        fn getgid() -> u32;
    }
    unsafe { (getuid(), getgid()) }
}

fn serve_connection<D: OpticalDevice>(
    mut stream: TcpStream,
    fs: Arc<Mutex<OverlayFs<D>>>,
    stop: Arc<AtomicBool>,
    auth: Arc<NfsAuthState>,
    active_conns: Arc<AtomicUsize>,
) {
    struct ConnGuard(Arc<AtomicUsize>);
    impl Drop for ConnGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let _conn_guard = ConnGuard(active_conns);

    let _ = catch_unwind(AssertUnwindSafe(move || {
        // On macOS/BSD, accept() inherits O_NONBLOCK from a non-blocking TcpListener!
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let (uid, gid) = current_uid_gid();

        let debug = std::env::var_os("MACUDF_NFS_DEBUG").is_some();
        let mut last_activity = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let req = match read_rpc_record(&mut stream, &stop) {
                Ok(RpcReadOutcome::Message(bytes)) => {
                    last_activity = Instant::now();
                    bytes
                }
                Ok(RpcReadOutcome::IdleTimeout) => {
                    if last_activity.elapsed() >= IDLE_CONN_TIMEOUT {
                        break;
                    }
                    continue;
                }
                Ok(RpcReadOutcome::Eof) => break,
                Err(_) => break,
            };

            let mut r = XdrReader::new(&req);
            let (Some(xid), Some(msg_type)) = (r.read_u32(), r.read_u32()) else {
                break;
            };
            if msg_type != RPC_CALL {
                continue;
            }
            let (Some(rpc_ver), Some(prog), Some(_vers), Some(proc_num)) =
                (r.read_u32(), r.read_u32(), r.read_u32(), r.read_u32())
            else {
                break;
            };
            if rpc_ver != 2 {
                let mut w = XdrWriter::new();
                w.write_u32(xid);
                w.write_u32(RPC_REPLY);
                w.write_u32(1); // MSG_DENIED
                w.write_u32(0); // RPC_MISMATCH
                w.write_u32(2); // low
                w.write_u32(2); // high
                if write_rpc_record(&mut stream, &w.buf).is_err() {
                    break;
                }
                continue;
            }
            // Skip credential & verifier auth blobs
            let _cred_flavor = r.read_u32();
            let _ = r.skip_opaque();
            let _verf_flavor = r.read_u32();
            let _ = r.skip_opaque();

            let mut w = XdrWriter::new();
            match prog {
                PROG_MOUNT => {
                    write_rpc_reply_header(&mut w, xid, SUCCESS);
                    if !handle_mount_proc(proc_num, &mut r, &mut w, &auth) {
                        w.buf.clear();
                        write_rpc_reply_header(&mut w, xid, PROC_UNAVAIL);
                    }
                }
                PROG_NFS => {
                    write_rpc_reply_header(&mut w, xid, SUCCESS);
                    match handle_nfs_proc(&fs, proc_num, &mut r, &mut w, uid, gid, &auth.fh_secret)
                    {
                        NfsProcOutcome::Ok => {}
                        NfsProcOutcome::GarbageArgs => {
                            w.buf.clear();
                            write_rpc_reply_header(&mut w, xid, GARBAGE_ARGS);
                        }
                        NfsProcOutcome::ProcUnavail => {
                            w.buf.clear();
                            write_rpc_reply_header(&mut w, xid, PROC_UNAVAIL);
                        }
                    }
                }
                _ => {
                    write_rpc_reply_header(&mut w, xid, PROG_UNAVAIL);
                }
            }
            if debug {
                let status_word = if w.buf.len() >= 28 {
                    u32::from_be_bytes(w.buf[24..28].try_into().unwrap())
                } else {
                    0
                };
                eprintln!(
                    "[nfs3] prog={prog} proc={proc_num} reply_len={} status={status_word}",
                    w.buf.len()
                );
            }
            if write_rpc_record(&mut stream, &w.buf).is_err() {
                break;
            }
        }
    }));
}

pub struct Nfs3MountHandle {
    mountpoint: PathBuf,
    port: u16,
    stop: Arc<AtomicBool>,
    active_conns: Arc<AtomicUsize>,
    accept_thread: Option<JoinHandle<()>>,
    unmounted: bool,
}

impl Nfs3MountHandle {
    fn start_server_internal<D: OpticalDevice + Send + 'static>(
        fs: Arc<Mutex<OverlayFs<D>>>,
        auth: Arc<NfsAuthState>,
    ) -> Result<(u16, Arc<AtomicBool>, Arc<AtomicUsize>, JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let active_conns = Arc::new(AtomicUsize::new(0));
        let active_conns_bg = Arc::clone(&active_conns);

        let accept_thread = thread::Builder::new()
            .name("macudf-nfs3-accept".into())
            .spawn(move || {
                let mut conn_handles: Vec<JoinHandle<()>> = Vec::new();
                let mut last_err_log: Option<Instant> = None;
                while !stop_bg.load(Ordering::Relaxed) {
                    conn_handles.retain(|h| !h.is_finished());
                    match listener.accept() {
                        Ok((stream, _addr)) => {
                            if active_conns_bg.load(Ordering::SeqCst) >= MAX_NFS_CONNS {
                                drop(stream);
                                continue;
                            }
                            active_conns_bg.fetch_add(1, Ordering::SeqCst);
                            let fs_clone = Arc::clone(&fs);
                            let stop_conn = Arc::clone(&stop_bg);
                            let auth_conn = Arc::clone(&auth);
                            let conns_clone = Arc::clone(&active_conns_bg);
                            match thread::Builder::new()
                                .name("macudf-nfs3-conn".into())
                                .spawn(move || {
                                    serve_connection(
                                        stream,
                                        fs_clone,
                                        stop_conn,
                                        auth_conn,
                                        conns_clone,
                                    )
                                }) {
                                Ok(h) => conn_handles.push(h),
                                Err(_) => {
                                    active_conns_bg.fetch_sub(1, Ordering::SeqCst);
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Err(e) => {
                            if last_err_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                                eprintln!("[macudf-nfs3] WARNING: accept() transient error: {e}");
                                last_err_log = Some(Instant::now());
                            }
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
                // Wait up to 2.5s for active connection threads to finish and join their handles cleanly
                let deadline = Instant::now() + Duration::from_millis(2500);
                while !conn_handles.is_empty() && Instant::now() < deadline {
                    let mut still_running = Vec::new();
                    for h in conn_handles {
                        if h.is_finished() {
                            let _ = h.join();
                        } else {
                            still_running.push(h);
                        }
                    }
                    conn_handles = still_running;
                    if !conn_handles.is_empty() {
                        thread::sleep(Duration::from_millis(25));
                    }
                }
            })?;

        Ok((port, stop, active_conns, accept_thread))
    }

    pub fn start_server_only<D: OpticalDevice + Send + 'static>(
        fs: Arc<Mutex<OverlayFs<D>>>,
    ) -> Result<(u16, Arc<AtomicBool>, JoinHandle<()>)> {
        let rand16 = random_bytes_16();
        let mut fh_secret = [0u8; 8];
        fh_secret.copy_from_slice(&rand16[0..8]);
        let auth = Arc::new(NfsAuthState {
            fh_secret,
            export_path: None,
            one_shot_mnt: false,
            mnt_consumed: AtomicBool::new(false),
        });
        let (port, stop, _conns, handle) = Self::start_server_internal(fs, auth)?;
        Ok((port, stop, handle))
    }

    /// Start server with full hardened auth (random 64-bit FH secret + one-shot secret export path).
    pub fn start_hardened_server_only<D: OpticalDevice + Send + 'static>(
        fs: Arc<Mutex<OverlayFs<D>>>,
    ) -> Result<(u16, String, Arc<AtomicBool>, JoinHandle<()>)> {
        let rand16 = random_bytes_16();
        let mut fh_secret = [0u8; 8];
        let mut exp_secret = [0u8; 8];
        fh_secret.copy_from_slice(&rand16[0..8]);
        exp_secret.copy_from_slice(&rand16[8..16]);
        let export_path = format!("/macudf-{}", hex_encode_8(&exp_secret));
        let auth = Arc::new(NfsAuthState {
            fh_secret,
            export_path: Some(export_path.clone()),
            one_shot_mnt: true,
            mnt_consumed: AtomicBool::new(false),
        });
        let (port, stop, _conns, handle) = Self::start_server_internal(fs, auth)?;
        Ok((port, export_path, stop, handle))
    }

    pub fn mount<D: OpticalDevice + Send + 'static>(
        fs: Arc<Mutex<OverlayFs<D>>>,
        mountpoint: &Path,
    ) -> Result<Self> {
        let rand16 = random_bytes_16();
        let mut fh_secret = [0u8; 8];
        let mut exp_secret = [0u8; 8];
        fh_secret.copy_from_slice(&rand16[0..8]);
        exp_secret.copy_from_slice(&rand16[8..16]);
        let export_path = format!("/macudf-{}", hex_encode_8(&exp_secret));
        let auth = Arc::new(NfsAuthState {
            fh_secret,
            export_path: Some(export_path.clone()),
            one_shot_mnt: true,
            mnt_consumed: AtomicBool::new(false),
        });
        let (port, stop, active_conns, accept_thread) = Self::start_server_internal(fs, auth)?;

        let opts = format!(
            "vers=3,tcp,port={port},mountport={port},nolocks,noac,nfc,soft,intr,rsize=65536,wsize=65536"
        );
        let remote = format!("127.0.0.1:{export_path}");
        let output = Command::new("/sbin/mount_nfs")
            .args(["-o", &opts, &remote])
            .arg(mountpoint)
            .output()?;

        if !output.status.success() {
            stop.store(true, Ordering::SeqCst);
            let _ = accept_thread.join();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(MountError::MountFailed(format!(
                "mount_nfs exited with {}: {}",
                output.status, stderr
            )));
        }

        Ok(Self {
            mountpoint: mountpoint.to_path_buf(),
            port,
            stop,
            active_conns,
            accept_thread: Some(accept_thread),
            unmounted: false,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn unmount(&mut self) -> Result<()> {
        if self.unmounted {
            return Ok(());
        }
        self.unmounted = true;
        let clean = crate::bounded_unmount(&self.mountpoint);
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
        let deadline = Instant::now() + Duration::from_millis(2500);
        while self.active_conns.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        if clean {
            Ok(())
        } else {
            Err(MountError::UnmountFailed(format!(
                "Mountpoint {} did not unmount cleanly",
                self.mountpoint.display()
            )))
        }
    }
}

impl Drop for Nfs3MountHandle {
    fn drop(&mut self) {
        let _ = self.unmount();
    }
}
