#[cfg(windows)]
use std::future::Future;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(windows)]
use std::sync::{Condvar, Mutex};
#[cfg(windows)]
use std::task::{Context, Poll, Wake, Waker};
#[cfg(windows)]
use std::thread;

use anymount_core::{
    BlobExecutor, CreateDisposition, DeleteKind, FsNode, IoCtx, ReadIntoOut, VfsPath, WriteOffset,
};
#[cfg(windows)]
use anymount_core::{
    BasicAttrPatch, SinkExecModel, Timestamp, VfsErrorKind, VfsPathRef,
};
#[cfg(windows)]
use anymount_source_local::{LocalConfig, LocalSource};
use anymount_source_memfs::MemFs;

#[cfg(windows)]
static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(windows)]
struct TempDirGuard(PathBuf);

#[cfg(windows)]
impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let base = if cfg!(windows) {
            std::env::temp_dir()
        } else {
            PathBuf::from("/tmp")
        };
        let pid = std::process::id();
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("anymount_test_{tag}_{pid}_{seq}"));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(windows)]
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Real blocking Future executor using Condvar + std::task::Wake (zero Tokio dependency!).
#[cfg(windows)]
fn block_on_real<F: Future>(fut: F) -> F::Output {
    struct ParkWake {
        notified: Mutex<bool>,
        cv: Condvar,
    }
    impl Wake for ParkWake {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            let mut g = self.notified.lock().unwrap();
            *g = true;
            self.cv.notify_one();
        }
    }

    let park = Arc::new(ParkWake {
        notified: Mutex::new(false),
        cv: Condvar::new(),
    });
    let waker = Waker::from(Arc::clone(&park));
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(fut);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
        let mut g = park.notified.lock().unwrap();
        while !*g {
            g = park.cv.wait(g).unwrap();
        }
        *g = false;
    }
}

#[test]
fn memfs_crud_unlink_while_open_and_shared_state() {
    let fs1 = MemFs::new(1);
    let fs2 = MemFs::from_state(Arc::clone(fs1.state()));
    let ctx = IoCtx::default();

    let dir = VfsPath::parse_posix("/docs").unwrap();
    let file = VfsPath::parse_posix("/docs/hello.txt").unwrap();
    let renamed = VfsPath::parse_posix("/docs/world.txt").unwrap();

    fs1.create_dir(&ctx, dir.as_ref()).unwrap_ready().unwrap();
    let (_, handle) = fs1
        .open_mutable(&ctx, file.as_ref(), CreateDisposition::CreateNew, true)
        .unwrap_ready()
        .unwrap();
    handle
        .write_slice(&ctx, WriteOffset::At(0), b"hello")
        .unwrap_ready()
        .unwrap();
    handle
        .write_slice(&ctx, WriteOffset::Append, b" world")
        .unwrap_ready()
        .unwrap();

    // Open a read-only BlobPlan through fs2 (shared state!).
    let (_, plan) = fs2.open_read(&ctx, file.as_ref()).unwrap_ready().unwrap();

    // Rename & delete while BOTH read BlobPlan and MutableBlobHandle are open!
    fs1.rename(&ctx, file.as_ref(), renamed.as_ref(), false)
        .unwrap_ready()
        .unwrap();
    fs1.delete(&ctx, renamed.as_ref(), DeleteKind::FileOnly)
        .unwrap_ready()
        .unwrap();

    // Existing open BlobPlan & MutableBlobHandle keep working seamlessly!
    handle
        .write_slice(&ctx, WriteOffset::Append, b"!")
        .unwrap_ready()
        .unwrap();
    let mut dst = [0u8; 32];
    match BlobExecutor::read_into(&plan, &ctx, 0, &mut dst).unwrap() {
        ReadIntoOut::Filled(n) => assert_eq!(&dst[..n], b"hello world!"),
        ReadIntoOut::Pending(_) => panic!("memfs must be sync"),
    }

    // List directory entries (returns full Vec<NodeMeta>, with optional limit).
    fs1.state().insert_file(file.as_ref(), b"abc".to_vec()).unwrap();
    let entries = fs1.list(&ctx, dir.as_ref(), None).unwrap_ready().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].canonical_name.as_ref(), "hello.txt");
    assert!(!entries[0].is_dir());
    assert_eq!(entries[0].blob_size(), Some(3));
}

#[cfg(windows)]
#[test]
fn win32_sync_local_concurrent_overlapped_append_and_rename_while_open() {
    let temp = TempDirGuard::new("win_sync");
    let src = LocalSource::bind(
        LocalConfig {
            root: temp.path().to_path_buf(),
            scope_tag: 100,
            writable: true,
            block_symlinks: false,
        },
        SinkExecModel::SyncThreadPool,
        None,
    )
    .unwrap();

    let ctx = IoCtx::default();
    let p = VfsPath::parse_posix("/data.bin").unwrap();
    let p_renamed = VfsPath::parse_posix("/data_moved.bin").unwrap();

    // Create and write using atomic FILE_FLAG_OVERLAPPED append (Offset = OffsetHigh = u32::MAX)!
    let (_, handle) = src
        .open_mutable(&ctx, p.as_ref(), CreateDisposition::CreateNew, true)
        .unwrap_ready()
        .unwrap();
    let payload: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
    handle
        .write_slice(&ctx, WriteOffset::At(0), &payload[..512])
        .unwrap_ready()
        .unwrap();
    handle
        .write_slice(&ctx, WriteOffset::Append, &payload[512..])
        .unwrap_ready()
        .unwrap();
    handle.flush(&ctx).unwrap_ready().unwrap();
    drop(handle);

    // Open 16 concurrent BlobPlans (active handle dedup collapses to 1 OS handle!)
    let mut plans = Vec::new();
    for _ in 0..16 {
        let (_, plan) = src.open_read(&ctx, p.as_ref()).unwrap_ready().unwrap();
        plans.push(plan);
    }

    // Rename file ON NTFS while 16 BlobPlans are open (proves FILE_SHARE_DELETE + handle-bound BlobPlan!)
    src.rename(&ctx, p.as_ref(), p_renamed.as_ref(), false)
        .unwrap_ready()
        .unwrap();

    // Read concurrently from 8 OS threads on the SAME opened overlapped handle!
    let expected = Arc::new(payload);
    let mut threads = Vec::new();
    for (idx, plan) in plans.into_iter().take(8).enumerate() {
        let exp = Arc::clone(&expected);
        threads.push(thread::spawn(move || {
            let ctx = IoCtx::default();
            for iter in 0..50 {
                let off = ((idx * 37 + iter * 13) % 900) as u64;
                let mut buf = [0u8; 100];
                match BlobExecutor::read_into(&plan, &ctx, off, &mut buf).unwrap() {
                    ReadIntoOut::Filled(n) => {
                        assert_eq!(n, 100);
                        assert_eq!(&buf, &exp[off as usize..off as usize + 100]);
                    }
                    ReadIntoOut::Pending(_) => panic!("SyncLocal must return Filled"),
                }
            }
        }));
    }
    for t in threads {
        t.join().unwrap();
    }

    // All handles dropped -> file can be deleted and immediately recreated with ZERO DELETE_PENDING lock leak!
    src.delete(&ctx, p_renamed.as_ref(), DeleteKind::FileOnly)
        .unwrap_ready()
        .unwrap();
    let (_, h2) = src
        .open_mutable(&ctx, p_renamed.as_ref(), CreateDisposition::CreateNew, true)
        .unwrap_ready()
        .unwrap();
    h2.write_slice(&ctx, WriteOffset::At(0), b"recreated")
        .unwrap_ready()
        .unwrap();
}

#[cfg(windows)]
#[test]
fn win32_async_iocp_read_write_and_future_drop_safety_stress() {
    let temp = TempDirGuard::new("win_iocp");
    let reactor = anymount_source_local::IocpReactor::new().unwrap();
    let src = LocalSource::bind(
        LocalConfig {
            root: temp.path().to_path_buf(),
            scope_tag: 200,
            writable: true,
            block_symlinks: false,
        },
        SinkExecModel::AsyncEventLoop,
        Some(Arc::clone(&reactor)),
    )
    .unwrap();

    let ctx = IoCtx::default();
    let p = VfsPath::parse_posix("/iocp_blob.bin").unwrap();

    // Write 512 KiB via real IOCP Proactor!
    let data: Vec<u8> = (0..512 * 1024).map(|i| ((i * 7 + 3) % 256) as u8).collect();
    let (_, handle) = block_on_real(src.open_mutable(
        &ctx,
        p.as_ref(),
        CreateDisposition::CreateNew,
        true,
    ))
    .unwrap();
    let written = block_on_real(handle.write_owned(
        &ctx,
        WriteOffset::At(0),
        anymount_core::Bytes::from(data.clone()),
    ))
    .unwrap();
    assert_eq!(written, data.len());
    block_on_real(handle.flush(&ctx)).unwrap();
    drop(handle);

    // Read via IOCP (with FILE_SKIP_COMPLETION_PORT_ON_SUCCESS!)
    let (_, plan) = block_on_real(src.open_read(&ctx, p.as_ref())).unwrap();

    let read_back = block_on_real(BlobExecutor::read_owned(&plan, &ctx, 0, data.len())).unwrap();
    assert_eq!(read_back, data);

    // Stress-test Proactor Future::drop safety: submit 200 IOCP reads, drop half immediately without polling,
    // await the other half, verify exact bytes and zero UAF/crash when reactor shuts down!
    for i in 0..200usize {
        let off = ((i * 1021) % (data.len() - 4096)) as u64;
        let fut = BlobExecutor::read_owned(&plan, &ctx, off, 4096);
        if i % 2 == 0 {
            // Drop immediately without awaiting (tests CancelIoEx + kernel-owned Arc<InFlightOp>!)
            drop(fut);
        } else {
            let chunk = block_on_real(fut).unwrap();
            assert_eq!(chunk, &data[off as usize..off as usize + 4096]);
        }
    }

    drop(plan);
    drop(src);
    drop(reactor);
}

#[cfg(windows)]
#[test]
fn nt_native_dir_enum_attrs_single_file_root_and_posix_unlink() {
    let temp = TempDirGuard::new("nt_native");
    let src = LocalSource::bind(
        LocalConfig {
            root: temp.path().to_path_buf(),
            scope_tag: 300,
            writable: true,
            block_symlinks: false,
        },
        SinkExecModel::SyncThreadPool,
        None,
    )
    .unwrap();
    let ctx = IoCtx::default();

    // 1. Create nested directory + multiple files via NtCreateFile(RootDirectory)
    let sub = VfsPath::parse_posix("/sub").unwrap();
    src.create_dir(&ctx, sub.as_ref()).unwrap_ready().unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        let p = VfsPath::parse_posix(&format!("/sub/{name}")).unwrap();
        let (_, h) = src
            .open_mutable(&ctx, p.as_ref(), CreateDisposition::CreateNew, true)
            .unwrap_ready()
            .unwrap();
        h.write_slice(&ctx, WriteOffset::At(0), name.as_bytes())
            .unwrap_ready()
            .unwrap();
    }

    // 2. NtQueryDirectoryFileEx bulk listing + limit + NodeKey consistency with lookup()
    let all = src.list(&ctx, sub.as_ref(), None).unwrap_ready().unwrap();
    assert_eq!(all.len(), 3);
    let limited = src.list(&ctx, sub.as_ref(), Some(2)).unwrap_ready().unwrap();
    assert_eq!(limited.len(), 2);
    for entry in &all {
        let p = VfsPath::parse_posix(&format!("/sub/{}", entry.canonical_name)).unwrap();
        let looked = src.lookup(&ctx, p.as_ref()).unwrap_ready().unwrap();
        assert_eq!(looked.key, entry.key, "list() and lookup() NodeKey must match");
        assert_eq!(looked.blob_size(), entry.blob_size());
    }

    // 3. NtSetInformationFile(Basic + EndOfFile)
    let target = VfsPath::parse_posix("/sub/a.txt").unwrap();
    let ts = Timestamp::new(1_700_000_000, 0);
    src.set_basic_attrs(
        &ctx,
        target.as_ref(),
        BasicAttrPatch {
            modified: Some(ts),
            readonly_attr: Some(true),
            ..Default::default()
        },
    )
    .unwrap_ready()
    .unwrap();
    let meta = src.lookup(&ctx, target.as_ref()).unwrap_ready().unwrap();
    assert!(meta.readonly_attr);
    assert_eq!(meta.timestamps.modified, Some(ts));

    // Clear readonly so we can reopen writable & test truncate + delete
    src.set_basic_attrs(
        &ctx,
        target.as_ref(),
        BasicAttrPatch {
            readonly_attr: Some(false),
            ..Default::default()
        },
    )
    .unwrap_ready()
    .unwrap();
    let (_, mh) = src
        .open_mutable(&ctx, target.as_ref(), CreateDisposition::OpenExisting, true)
        .unwrap_ready()
        .unwrap();
    mh.set_len(&ctx, 2).unwrap_ready().unwrap();
    let m2 = mh.current_meta(&ctx).unwrap_ready().unwrap();
    assert_eq!(m2.blob_size(), Some(2));
    drop(mh);

    // 4. Relative / dot-segment root paths (e.g. `.` and `sub/..`) normalize cleanly for NtCreateFile!
    let dot_root = temp.path().join("sub").join("..");
    let dot_src = LocalSource::bind(
        LocalConfig {
            root: dot_root,
            scope_tag: 302,
            writable: false,
            block_symlinks: false,
        },
        SinkExecModel::SyncThreadPool,
        None,
    )
    .unwrap();
    assert!(
        dot_src
            .lookup(&ctx, VfsPath::parse_posix("/sub/b.txt").unwrap().as_ref())
            .unwrap_ready()
            .is_ok()
    );
    drop(dot_src);

    // 5. Single-file LocalSource root (tests nt_reopen_handle for lookup/open_read/list)
    let single_path = temp.path().join("sub").join("b.txt");
    let single_src = LocalSource::bind(
        LocalConfig {
            root: single_path,
            scope_tag: 301,
            writable: false,
            block_symlinks: false,
        },
        SinkExecModel::SyncThreadPool,
        None,
    )
    .unwrap();
    let root_meta = single_src
        .lookup(&ctx, VfsPathRef::ROOT)
        .unwrap_ready()
        .unwrap();
    assert!(!root_meta.is_dir());
    assert_eq!(root_meta.blob_size(), Some(5));
    let list_err = single_src
        .list(&ctx, VfsPathRef::ROOT, None)
        .unwrap_ready()
        .unwrap_err();
    assert_eq!(list_err.kind(), VfsErrorKind::NotADirectory);
    let (_, single_plan) = single_src
        .open_read(&ctx, VfsPathRef::ROOT)
        .unwrap_ready()
        .unwrap();
    let mut sb = [0u8; 16];
    match BlobExecutor::read_into(&single_plan, &ctx, 0, &mut sb).unwrap() {
        ReadIntoOut::Filled(n) => assert_eq!(&sb[..n], b"b.txt"),
        ReadIntoOut::Pending(_) => panic!("sync"),
    }
    drop(single_plan);
    drop(single_src);

    // 5. POSIX unlink-while-open on NTFS (`FILE_DISPOSITION_POSIX_SEMANTICS`):
    // keep BlobPlan open, unlink file, immediately recreate same path with new bytes,
    // and verify the old BlobPlan STILL reads original bytes!
    let live_path = VfsPath::parse_posix("/sub/c.txt").unwrap();
    let (_, old_plan) = src
        .open_read(&ctx, live_path.as_ref())
        .unwrap_ready()
        .unwrap();
    src.delete(&ctx, live_path.as_ref(), DeleteKind::FileOnly)
        .unwrap_ready()
        .unwrap();
    // On NTFS (Win10+), POSIX unlink removes the directory entry immediately while old handle stays valid.
    // On non-NTFS volumes (e.g. FAT/exFAT RAMDisk), legacy disposition returns DeletePending until close.
    match src
        .open_mutable(&ctx, live_path.as_ref(), CreateDisposition::CreateNew, true)
        .unwrap_ready()
    {
        Ok((_, new_h)) => {
            new_h
                .write_slice(&ctx, WriteOffset::At(0), b"NEW_DATA")
                .unwrap_ready()
                .unwrap();
            let mut old_buf = [0u8; 16];
            match BlobExecutor::read_into(&old_plan, &ctx, 0, &mut old_buf).unwrap() {
                ReadIntoOut::Filled(n) => assert_eq!(&old_buf[..n], b"c.txt"),
                ReadIntoOut::Pending(_) => panic!("sync"),
            }
            drop(new_h);
        }
        Err(e) => {
            assert!(
                matches!(
                    e.kind(),
                    VfsErrorKind::DeletePending | VfsErrorKind::PermissionDenied
                ),
                "unexpected error on non-POSIX volume: {e}"
            );
        }
    }
    drop(old_plan);
    drop(src);
}

#[cfg(windows)]
#[test]
fn nt_single_syscall_junction_follow_by_default_and_obj_dont_reparse_opt_in() {
    let temp = TempDirGuard::new("nt_junction");
    let root_dir = temp.path().join("root");
    let outside_dir = temp.path().join("outside");
    std::fs::create_dir_all(&root_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("secret.txt"), b"outside_payload").unwrap();

    let junc_path = root_dir.join("ext_junc");
    let status = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            junc_path.to_str().unwrap(),
            outside_dir.to_str().unwrap(),
        ])
        .output()
        .expect("run cmd mklink /J");
    if !status.status.success() {
        // Non-NTFS temp volume cannot create junctions; skip cleanly.
        return;
    }

    let ctx = IoCtx::default();
    let through_junc = VfsPath::parse_posix("/ext_junc/secret.txt").unwrap();

    // 1. Default (`block_symlinks = false`): follows NTFS junction seamlessly in 1 NtCreateFile syscall!
    let src_allow = LocalSource::bind(
        LocalConfig {
            root: root_dir.clone(),
            scope_tag: 400,
            writable: false,
            block_symlinks: false,
        },
        SinkExecModel::SyncThreadPool,
        None,
    )
    .unwrap();
    let (_, plan) = src_allow
        .open_read(&ctx, through_junc.as_ref())
        .unwrap_ready()
        .unwrap();
    let mut buf = [0u8; 32];
    match BlobExecutor::read_into(&plan, &ctx, 0, &mut buf).unwrap() {
        ReadIntoOut::Filled(n) => assert_eq!(&buf[..n], b"outside_payload"),
        ReadIntoOut::Pending(_) => panic!("sync"),
    }
    drop(plan);
    drop(src_allow);

    // 2. Opt-in (`block_symlinks = true`): sets OBJ_DONT_REPARSE on single NtCreateFile syscall
    // and atomically rejects traversing intermediate NTFS junction with STATUS_REPARSE_POINT_ENCOUNTERED!
    let src_block = LocalSource::bind(
        LocalConfig {
            root: root_dir.clone(),
            scope_tag: 401,
            writable: false,
            block_symlinks: true,
        },
        SinkExecModel::SyncThreadPool,
        None,
    )
    .unwrap();
    let err = src_block
        .open_read(&ctx, through_junc.as_ref())
        .unwrap_ready()
        .unwrap_err();
    assert_eq!(
        err.kind(),
        VfsErrorKind::PermissionDenied,
        "OBJ_DONT_REPARSE must reject intermediate junction with PermissionDenied, got: {err}"
    );
    drop(src_block);
    // Clean up junction explicitly before TempDirGuard::drop so remove_dir_all doesn't delete outside_dir.
    let _ = std::fs::remove_dir(&junc_path);
}

#[test]
fn windows_local_volume_space_hint_reports_real_ntfs_capacity() {
    let temp = TempDirGuard::new("vol_space");
    let ctx = IoCtx::default();

    let sync_rw = LocalSource::bind(
        LocalConfig {
            root: temp.path().to_path_buf(),
            scope_tag: 500,
            writable: true,
            block_symlinks: false,
        },
        SinkExecModel::SyncThreadPool,
        None,
    )
    .unwrap();
    let rw_space = sync_rw
        .volume_space_hint(&ctx)
        .unwrap_ready()
        .expect("Windows NtQueryVolumeInformationFile must return real volume space");
    assert!(rw_space.total_bytes > 0);
    assert!(rw_space.free_bytes <= rw_space.total_bytes);
    assert!(rw_space.available_bytes <= rw_space.total_bytes);

    let async_ro = LocalSource::bind(
        LocalConfig {
            root: temp.path().to_path_buf(),
            scope_tag: 501,
            writable: false,
            block_symlinks: false,
        },
        SinkExecModel::AsyncEventLoop,
        None,
    )
    .unwrap();
    let ro_space = futures_lite::future::block_on(async_ro.volume_space_hint(&ctx))
        .expect("read-only async LocalSource must still report real total_bytes");
    assert_eq!(ro_space.total_bytes, rw_space.total_bytes);
    assert_eq!(ro_space.free_bytes, 0);
    assert_eq!(ro_space.available_bytes, 0);
}
