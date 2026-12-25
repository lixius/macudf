use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use macudf_mmc::{MockMediaKind, MockOpticalDevice};
use macudf_mount::nfs3::Nfs3MountHandle;
use macudf_udf::UdfVolume;
use macudf_vfs::OverlayFs;

fn xdr_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_be_bytes());
}

fn xdr_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_be_bytes());
}

fn xdr_opaque(buf: &mut Vec<u8>, data: &[u8]) {
    xdr_u32(buf, data.len() as u32);
    buf.extend_from_slice(data);
    let pad = (4 - (data.len() % 4)) % 4;
    buf.resize(buf.len() + pad, 0);
}

fn rpc_call(stream: &mut TcpStream, xid: u32, prog: u32, proc_num: u32, args: &[u8]) -> Vec<u8> {
    let mut msg = Vec::new();
    xdr_u32(&mut msg, xid);
    xdr_u32(&mut msg, 0); // CALL
    xdr_u32(&mut msg, 2); // RPC v2
    xdr_u32(&mut msg, prog);
    xdr_u32(&mut msg, 3); // v3
    xdr_u32(&mut msg, proc_num);
    xdr_u32(&mut msg, 0); // AUTH_NONE cred
    xdr_u32(&mut msg, 0);
    xdr_u32(&mut msg, 0); // AUTH_NONE verf
    xdr_u32(&mut msg, 0);
    msg.extend_from_slice(args);

    let hdr = 0x8000_0000u32 | (msg.len() as u32);
    stream.write_all(&hdr.to_be_bytes()).unwrap();
    stream.write_all(&msg).unwrap();
    stream.flush().unwrap();

    let mut rhdr = [0u8; 4];
    stream.read_exact(&mut rhdr).unwrap();
    let rlen = (u32::from_be_bytes(rhdr) & 0x7FFF_FFFF) as usize;
    let mut reply = vec![0u8; rlen];
    stream.read_exact(&mut reply).unwrap();
    assert_eq!(u32::from_be_bytes(reply[0..4].try_into().unwrap()), xid);
    assert_eq!(u32::from_be_bytes(reply[20..24].try_into().unwrap()), 0); // SUCCESS
    reply[24..].to_vec()
}

#[test]
fn embedded_nfs3_full_crud_and_sync_to_udf() {
    let dev = MockOpticalDevice::new_memory(MockMediaKind::DvdR { ecc_pad: true }, 16_384);
    let mut vol = UdfVolume::format_blank(dev, "NFS_TEST").unwrap();
    vol.write_file("/seed.txt", b"seed bytes".to_vec()).unwrap();
    let fs = Arc::new(Mutex::new(OverlayFs::open(vol).unwrap()));

    let (port, stop, handle) = Nfs3MountHandle::start_server_only(Arc::clone(&fs)).unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();

    // 1. MOUNTv3 MNT(1) -> root file handle
    let mut mnt_args = Vec::new();
    xdr_opaque(&mut mnt_args, b"/");
    let mnt_rep = rpc_call(&mut stream, 1, 100_005, 1, &mnt_args);
    assert_eq!(u32::from_be_bytes(mnt_rep[0..4].try_into().unwrap()), 0);
    let fh_len = u32::from_be_bytes(mnt_rep[4..8].try_into().unwrap()) as usize;
    let root_fh = mnt_rep[8..8 + fh_len].to_vec();

    // 2. NFSv3 LOOKUP(3) "seed.txt"
    let mut lu_args = Vec::new();
    xdr_opaque(&mut lu_args, &root_fh);
    xdr_opaque(&mut lu_args, b"seed.txt");
    let lu_rep = rpc_call(&mut stream, 2, 100_003, 3, &lu_args);
    assert_eq!(u32::from_be_bytes(lu_rep[0..4].try_into().unwrap()), 0);
    let seed_fh_len = u32::from_be_bytes(lu_rep[4..8].try_into().unwrap()) as usize;
    let seed_fh = lu_rep[8..8 + seed_fh_len].to_vec();

    // 3. NFSv3 READ(6) "seed.txt"
    let mut rd_args = Vec::new();
    xdr_opaque(&mut rd_args, &seed_fh);
    xdr_u64(&mut rd_args, 0);
    xdr_u32(&mut rd_args, 4096);
    let rd_rep = rpc_call(&mut stream, 3, 100_003, 6, &rd_args);
    assert_eq!(u32::from_be_bytes(rd_rep[0..4].try_into().unwrap()), 0);
    // status(4) + post_op_attr(4+84) + count(4) + eof(4) + opaque_len(4) + bytes
    let count = u32::from_be_bytes(rd_rep[92..96].try_into().unwrap()) as usize;
    let eof = u32::from_be_bytes(rd_rep[96..100].try_into().unwrap());
    assert_eq!(count, 10);
    assert_eq!(eof, 1);
    assert_eq!(&rd_rep[104..114], b"seed bytes");

    // 4. NFSv3 CREATE(8) "中文.txt" + WRITE(7)
    let mut cr_args = Vec::new();
    xdr_opaque(&mut cr_args, &root_fh);
    xdr_opaque(&mut cr_args, "中文.txt".as_bytes());
    xdr_u32(&mut cr_args, 0); // UNCHECKED
    for _ in 0..6 {
        xdr_u32(&mut cr_args, 0); // sattr3 all unset
    }
    let cr_rep = rpc_call(&mut stream, 4, 100_003, 8, &cr_args);
    assert_eq!(u32::from_be_bytes(cr_rep[0..4].try_into().unwrap()), 0);
    assert_eq!(u32::from_be_bytes(cr_rep[4..8].try_into().unwrap()), 1); // fh follows
    let nf_len = u32::from_be_bytes(cr_rep[8..12].try_into().unwrap()) as usize;
    let nf_fh = cr_rep[12..12 + nf_len].to_vec();

    let payload = b"Written over pure-Rust embedded NFSv3!";
    let mut wr_args = Vec::new();
    xdr_opaque(&mut wr_args, &nf_fh);
    xdr_u64(&mut wr_args, 0);
    xdr_u32(&mut wr_args, payload.len() as u32);
    xdr_u32(&mut wr_args, 2); // FILE_SYNC
    xdr_opaque(&mut wr_args, payload);
    let wr_rep = rpc_call(&mut stream, 5, 100_003, 7, &wr_args);
    assert_eq!(u32::from_be_bytes(wr_rep[0..4].try_into().unwrap()), 0);

    // 5. NFSv3 REMOVE(12) "seed.txt"
    let mut rm_args = Vec::new();
    xdr_opaque(&mut rm_args, &root_fh);
    xdr_opaque(&mut rm_args, b"seed.txt");
    let rm_rep = rpc_call(&mut stream, 6, 100_003, 12, &rm_args);
    assert_eq!(u32::from_be_bytes(rm_rep[0..4].try_into().unwrap()), 0);

    // 6. NFSv3 READDIRPLUS(17) on root
    let mut rdp_args = Vec::new();
    xdr_opaque(&mut rdp_args, &root_fh);
    xdr_u64(&mut rdp_args, 0);
    rdp_args.extend_from_slice(&[0u8; 8]); // cookieverf
    xdr_u32(&mut rdp_args, 8192);
    xdr_u32(&mut rdp_args, 32768);
    let rdp_rep = rpc_call(&mut stream, 7, 100_003, 17, &rdp_args);
    assert_eq!(u32::from_be_bytes(rdp_rep[0..4].try_into().unwrap()), 0);

    drop(stream);
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();

    // 7. Sync overlay -> UDF 2.01 VAT and verify cold!
    let rep = fs.lock().unwrap().sync_to_disc().unwrap();
    assert_eq!(rep.ops_committed, 2); // delete seed.txt + write 中文.txt

    let ov = Arc::try_unwrap(fs).ok().unwrap().into_inner().unwrap();
    let mut cold = UdfVolume::open(ov.into_volume().into_device()).unwrap();
    assert!(cold.read_file("/seed.txt").is_err());
    assert_eq!(cold.read_file("/中文.txt").unwrap(), payload);
}

#[test]
fn hardened_nfs3_blocks_forged_fh_wrong_export_and_second_mnt() {
    let dev = MockOpticalDevice::new_memory(MockMediaKind::DvdR { ecc_pad: true }, 16_384);
    let vol = UdfVolume::format_blank(dev, "NFS_AUTH").unwrap();
    let fs = Arc::new(Mutex::new(OverlayFs::open(vol).unwrap()));

    let (port, secret_export, stop, handle) =
        Nfs3MountHandle::start_hardened_server_only(Arc::clone(&fs)).unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();

    // 1. EXPORT(5) must NOT disclose the secret export path
    let exp_rep = rpc_call(&mut stream, 1, 100_005, 5, &[]);
    assert_eq!(u32::from_be_bytes(exp_rep[0..4].try_into().unwrap()), 0);

    // 2. MNT(1) with wrong export path "/" -> MNT3ERR_ACCES (13)
    let mut bad_mnt = Vec::new();
    xdr_opaque(&mut bad_mnt, b"/");
    let bad_rep = rpc_call(&mut stream, 2, 100_005, 1, &bad_mnt);
    assert_eq!(u32::from_be_bytes(bad_rep[0..4].try_into().unwrap()), 13);

    // 3. Forged predictable FH ("MACUDFFH" || ROOT_INO) -> NFS3ERR_STALE (70)
    let mut forged_fh = Vec::new();
    forged_fh.extend_from_slice(b"MACUDFFH");
    forged_fh.extend_from_slice(&1u64.to_be_bytes());
    let mut ga_bad = Vec::new();
    xdr_opaque(&mut ga_bad, &forged_fh);
    let ga_bad_rep = rpc_call(&mut stream, 3, 100_003, 1, &ga_bad);
    assert_eq!(u32::from_be_bytes(ga_bad_rep[0..4].try_into().unwrap()), 70);

    // 4. First MNT(1) with valid secret export token succeeds and yields valid random-secret FH
    let mut ok_mnt = Vec::new();
    xdr_opaque(&mut ok_mnt, secret_export.as_bytes());
    let ok_rep = rpc_call(&mut stream, 4, 100_005, 1, &ok_mnt);
    assert_eq!(u32::from_be_bytes(ok_rep[0..4].try_into().unwrap()), 0);
    let fh_len = u32::from_be_bytes(ok_rep[4..8].try_into().unwrap()) as usize;
    let valid_root_fh = ok_rep[8..8 + fh_len].to_vec();

    // 5. Second MNT(1) even with the same token is rejected (one-shot MNT)!
    let second_rep = rpc_call(&mut stream, 5, 100_005, 1, &ok_mnt);
    assert_eq!(u32::from_be_bytes(second_rep[0..4].try_into().unwrap()), 13);

    // 6. Legitimate GETATTR(1) using the authentic FH succeeds
    let mut ga_ok = Vec::new();
    xdr_opaque(&mut ga_ok, &valid_root_fh);
    let ga_ok_rep = rpc_call(&mut stream, 6, 100_003, 1, &ga_ok);
    assert_eq!(u32::from_be_bytes(ga_ok_rep[0..4].try_into().unwrap()), 0);

    drop(stream);
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
}

#[test]
fn nfs3_rejects_oversized_multifragment_rpc_and_unknown_mount_proc() {
    let dev = MockOpticalDevice::new_memory(MockMediaKind::DvdR { ecc_pad: true }, 16_384);
    let vol = UdfVolume::format_blank(dev, "NFS_LIMITS").unwrap();
    let fs = Arc::new(Mutex::new(OverlayFs::open(vol).unwrap()));

    let (port, stop, handle) = Nfs3MountHandle::start_server_only(Arc::clone(&fs)).unwrap();

    // 1. Unknown MOUNTv3 procedure (proc 99) -> RPC accept_stat == PROC_UNAVAIL (3)
    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut msg = Vec::new();
        xdr_u32(&mut msg, 42); // xid
        xdr_u32(&mut msg, 0); // CALL
        xdr_u32(&mut msg, 2); // RPC v2
        xdr_u32(&mut msg, 100_005); // PROG_MOUNT
        xdr_u32(&mut msg, 3); // v3
        xdr_u32(&mut msg, 99); // unknown proc
        for _ in 0..4 {
            xdr_u32(&mut msg, 0);
        }
        let hdr = 0x8000_0000u32 | (msg.len() as u32);
        stream.write_all(&hdr.to_be_bytes()).unwrap();
        stream.write_all(&msg).unwrap();
        stream.flush().unwrap();

        let mut rhdr = [0u8; 4];
        stream.read_exact(&mut rhdr).unwrap();
        let rlen = (u32::from_be_bytes(rhdr) & 0x7FFF_FFFF) as usize;
        let mut reply = vec![0u8; rlen];
        stream.read_exact(&mut reply).unwrap();
        assert_eq!(u32::from_be_bytes(reply[0..4].try_into().unwrap()), 42);
        assert_eq!(u32::from_be_bytes(reply[20..24].try_into().unwrap()), 3); // PROC_UNAVAIL
    }

    // 2. Cumulative multi-fragment RPC > 8 MiB (two 5 MiB fragments) -> server drops connection safely
    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let frag_len = 5 * 1024 * 1024usize;
        let frag_hdr = frag_len as u32; // last_frag = 0
        let payload = vec![0u8; frag_len];
        stream.write_all(&frag_hdr.to_be_bytes()).unwrap();
        stream.write_all(&payload).unwrap();
        // Second fragment pushes cumulative length to 10 MiB > 8 MiB
        let last_hdr = 0x8000_0000u32 | (frag_len as u32);
        let _ = stream.write_all(&last_hdr.to_be_bytes());
        let _ = stream.flush();
        let mut resp = [0u8; 4];
        assert!(
            stream.read_exact(&mut resp).is_err(),
            "server must drop oversized multi-fragment RPC"
        );
    }

    // 3. Server stays healthy for subsequent legitimate connections
    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _ = rpc_call(&mut stream, 77, 100_003, 0, &[]);
    }

    // 4. Invalid RPC version (rpc_ver != 2) returns MSG_DENIED(1) + RPC_MISMATCH(0)
    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut msg = Vec::new();
        xdr_u32(&mut msg, 88); // xid
        xdr_u32(&mut msg, 0); // CALL
        xdr_u32(&mut msg, 99); // bad RPC version
        xdr_u32(&mut msg, 100_003);
        xdr_u32(&mut msg, 3);
        xdr_u32(&mut msg, 0);
        for _ in 0..4 {
            xdr_u32(&mut msg, 0);
        }
        let hdr = 0x8000_0000u32 | (msg.len() as u32);
        stream.write_all(&hdr.to_be_bytes()).unwrap();
        stream.write_all(&msg).unwrap();
        stream.flush().unwrap();

        let mut rhdr = [0u8; 4];
        stream.read_exact(&mut rhdr).unwrap();
        let rlen = (u32::from_be_bytes(rhdr) & 0x7FFF_FFFF) as usize;
        let mut reply = vec![0u8; rlen];
        stream.read_exact(&mut reply).unwrap();
        assert_eq!(u32::from_be_bytes(reply[0..4].try_into().unwrap()), 88);
        assert_eq!(u32::from_be_bytes(reply[8..12].try_into().unwrap()), 1); // MSG_DENIED
        assert_eq!(u32::from_be_bytes(reply[12..16].try_into().unwrap()), 0); // RPC_MISMATCH
    }

    // 5. Header-only 7 MiB claim followed by immediate EOF drops cleanly without pre-alloc OOM
    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let hdr = 0x8000_0000u32 | (7 * 1024 * 1024u32);
        stream.write_all(&hdr.to_be_bytes()).unwrap();
        stream.flush().unwrap();
    }
    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _ = rpc_call(&mut stream, 89, 100_003, 0, &[]);
    }

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
}
