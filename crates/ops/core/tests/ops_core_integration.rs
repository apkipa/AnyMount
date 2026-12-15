use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

#[cfg(windows)]
use anymount_core::DeleteKind;
use anymount_core::{
    BlobExecutor, CreateDisposition, FsNode, IoCtx, LogicalRange, VfsErrorKind, VfsPath,
    VfsPathRef, WriteOffset,
};
use anymount_ops::{
    CasePolicy, FilterNode, OverlayNode, OverlayState, SubRangeNode, WhiteoutMode,
};
use anymount_source_memfs::MemFs;

fn block_on_sync_future<F: Future>(fut: F) -> F::Output {
    let mut cx = Context::from_waker(Waker::noop());
    let mut fut = Box::pin(fut);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

#[test]
fn overlay_ancestor_file_over_dir_truncation_and_subrange_xor() {
    let ctx = IoCtx::default();
    let lower = Arc::new(MemFs::new(1));
    let upper = Arc::new(MemFs::new(2));

    lower
        .state()
        .insert_file(
            VfsPath::parse_posix("/sub/deep/a.bin").unwrap().as_ref(),
            b"HEADER_0123456789".to_vec(),
        )
        .unwrap();
    // Upper puts a regular FILE at `/sub`, occluding lower's directory `/sub` and all descendants!
    upper
        .state()
        .insert_file(
            VfsPath::parse_posix("/sub").unwrap().as_ref(),
            b"I am a file".to_vec(),
        )
        .unwrap();

    let ov = OverlayNode::try_new(
        vec![Arc::clone(&lower) as Arc<dyn FsNode>],
        Some(upper as Arc<dyn FsNode>),
        OverlayState::new(),
        WhiteoutMode::Memory,
        CasePolicy::Shadow,
        9,
    )
    .unwrap();

    assert!(
        block_on_sync_future(ov.lookup(&ctx, VfsPath::parse_posix("/sub").unwrap().as_ref()))
            .unwrap()
            .is_blob()
    );
    assert_eq!(
        block_on_sync_future(
            ov.lookup(&ctx, VfsPath::parse_posix("/sub/deep/a.bin").unwrap().as_ref())
        )
        .unwrap_err()
        .kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        block_on_sync_future(
            ov.open_read(&ctx, VfsPath::parse_posix("/sub/deep/a.bin").unwrap().as_ref())
        )
        .unwrap_err()
        .kind(),
        VfsErrorKind::NotFound,
        "overlay open_read must not leak lower file occluded by upper file ancestor"
    );

    // Also verify async upper (returning MaybeAsync::pending) enforces the same occlusion!
    struct AsyncWrap(Arc<dyn FsNode>);
    impl FsNode for AsyncWrap {
        fn capabilities(&self) -> anymount_core::Capabilities {
            self.0.capabilities()
        }
        fn lookup(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
        ) -> anymount_core::MaybeAsync<anymount_core::VfsResult<anymount_core::NodeMeta>> {
            let inner = Arc::clone(&self.0);
            let ctx = ctx.clone();
            let path = path.to_owned_path();
            anymount_core::MaybeAsync::pending(async move { inner.lookup(&ctx, path.as_ref()).await })
        }
        fn list(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            limit: Option<usize>,
        ) -> anymount_core::MaybeAsync<anymount_core::VfsResult<Vec<anymount_core::NodeMeta>>> {
            let inner = Arc::clone(&self.0);
            let ctx = ctx.clone();
            let path = path.to_owned_path();
            anymount_core::MaybeAsync::pending(async move {
                inner.list(&ctx, path.as_ref(), limit).await
            })
        }
        fn open_read(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
        ) -> anymount_core::MaybeAsync<
            anymount_core::VfsResult<(anymount_core::NodeMeta, anymount_core::BlobPlan)>,
        > {
            let inner = Arc::clone(&self.0);
            let ctx = ctx.clone();
            let path = path.to_owned_path();
            anymount_core::MaybeAsync::pending(async move {
                inner.open_read(&ctx, path.as_ref()).await
            })
        }
    }

    let upper_async_mem = Arc::new(MemFs::new(3));
    upper_async_mem
        .state()
        .insert_file(
            VfsPath::parse_posix("/sub").unwrap().as_ref(),
            b"async upper file".to_vec(),
        )
        .unwrap();
    let ov_async = OverlayNode::try_new(
        vec![Arc::clone(&lower) as Arc<dyn FsNode>],
        Some(Arc::new(AsyncWrap(upper_async_mem)) as Arc<dyn FsNode>),
        OverlayState::new(),
        WhiteoutMode::Memory,
        CasePolicy::Shadow,
        10,
    )
    .unwrap();
    assert_eq!(
        futures_lite::future::block_on(
            ov_async.open_read(&ctx, VfsPath::parse_posix("/sub/deep/a.bin").unwrap().as_ref())
        )
        .unwrap_err()
        .kind(),
        VfsErrorKind::NotFound,
        "overlay open_read with async upper must not leak lower file behind upper file ancestor"
    );

    // Verify SubRangeNode strips 7-byte header cleanly on lower!
    let sliced = SubRangeNode::new(lower as Arc<dyn FsNode>, LogicalRange::exact(7, 10), 11);
    let (meta, plan) = block_on_sync_future(
        sliced.open_read(&ctx, VfsPath::parse_posix("/sub/deep/a.bin").unwrap().as_ref()),
    )
    .unwrap();
    assert_eq!(meta.blob_fingerprint().unwrap().size, Some(10));
    let bytes = block_on_sync_future(BlobExecutor::read_owned(&plan, &ctx, 0, 32)).unwrap();
    assert_eq!(&bytes[..], b"0123456789");
}

#[cfg(windows)]
#[test]
fn dual_sink_sync_and_iocp_share_overlay_state_on_real_win32_files() {
    use std::sync::{Condvar, Mutex};
    use std::task::Wake;

    use anymount_core::{ReadIntoOut, SinkExecModel};
    use anymount_source_local::{IocpReactor, LocalConfig, LocalSource};

    struct ParkWake {
        flag: Mutex<bool>,
        cv: Condvar,
    }
    impl Wake for ParkWake {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            let mut g = self.flag.lock().unwrap();
            *g = true;
            self.cv.notify_one();
        }
    }
    fn block_on_iocp<F: Future>(fut: F) -> F::Output {
        let p = Arc::new(ParkWake {
            flag: Mutex::new(false),
            cv: Condvar::new(),
        });
        let w = Waker::from(Arc::clone(&p));
        let mut cx = Context::from_waker(&w);
        let mut fut = Box::pin(fut);
        loop {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
            let mut g = p.flag.lock().unwrap();
            while !*g {
                g = p.cv.wait(g).unwrap();
            }
            *g = false;
        }
    }

    let root = std::env::temp_dir().join(format!("anymount_dual_sink_{}", std::process::id()));
    let lower_dir = root.join("lower");
    let upper_dir = root.join("upper");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&lower_dir).unwrap();
    std::fs::create_dir_all(&upper_dir).unwrap();
    std::fs::write(lower_dir.join("note.txt"), b"original_disk_content").unwrap();

    let reactor = IocpReactor::new().unwrap();
    let shared_overlay_state = OverlayState::new();

    // Sink 1 (SyncThreadPool): statically bound to SyncLocal!
    let sync_lower = Arc::new(
        LocalSource::bind(
            LocalConfig {
                root: lower_dir.clone(),
                scope_tag: 1,
                writable: false,
                block_symlinks: false,
            },
            SinkExecModel::SyncThreadPool,
            None,
        )
        .unwrap(),
    );
    let sync_upper = Arc::new(
        LocalSource::bind(
            LocalConfig {
                root: upper_dir.clone(),
                scope_tag: 2,
                writable: true,
                block_symlinks: false,
            },
            SinkExecModel::SyncThreadPool,
            None,
        )
        .unwrap(),
    );
    let winfsp_overlay = OverlayNode::try_new(
        vec![sync_lower],
        Some(sync_upper),
        Arc::clone(&shared_overlay_state),
        WhiteoutMode::Memory,
        CasePolicy::Shadow,
        10,
    )
    .unwrap();

    // Sink 2 (AsyncEventLoop): statically bound to AsyncLocal (IOCP), sharing OverlayState!
    let async_lower = Arc::new(
        LocalSource::bind(
            LocalConfig {
                root: lower_dir,
                scope_tag: 1,
                writable: false,
                block_symlinks: false,
            },
            SinkExecModel::AsyncEventLoop,
            Some(Arc::clone(&reactor)),
        )
        .unwrap(),
    );
    let async_upper = Arc::new(
        LocalSource::bind(
            LocalConfig {
                root: upper_dir,
                scope_tag: 2,
                writable: true,
                block_symlinks: false,
            },
            SinkExecModel::AsyncEventLoop,
            Some(Arc::clone(&reactor)),
        )
        .unwrap(),
    );
    let webdav_overlay = OverlayNode::try_new(
        vec![async_lower],
        Some(async_upper),
        Arc::clone(&shared_overlay_state),
        WhiteoutMode::Memory,
        CasePolicy::Shadow,
        10,
    )
    .unwrap();

    let ctx = IoCtx::default();
    let p = VfsPath::parse_posix("/note.txt").unwrap();

    // 1. Sync Sink reads synchronously (0 Future boxing, Filled directly into stack buffer!)
    let (_, sync_plan) = winfsp_overlay
        .open_read(&ctx, p.as_ref())
        .unwrap_ready()
        .unwrap();
    let mut stack_buf = [0u8; 64];
    match BlobExecutor::read_into(&sync_plan, &ctx, 0, &mut stack_buf).unwrap() {
        ReadIntoOut::Filled(n) => assert_eq!(&stack_buf[..n], b"original_disk_content"),
        ReadIntoOut::Pending(_) => panic!("SyncLocal must stay sync!"),
    }
    drop(sync_plan);

    // 2. Async Sink performs Copy-Up + write via real IOCP!
    let (_, handle) = block_on_iocp(webdav_overlay.open_mutable(
        &ctx,
        p.as_ref(),
        CreateDisposition::OpenExisting,
        true,
    ))
    .unwrap();
    block_on_iocp(handle.write_owned(&ctx, WriteOffset::Append, anymount_core::Bytes::from_static(b"_via_iocp"))).unwrap();
    block_on_iocp(handle.flush(&ctx)).unwrap();
    drop(handle);

    // 3. Sync Sink immediately sees the IOCP-written Copy-Up result coherently!
    let (_, sync_plan2) = winfsp_overlay
        .open_read(&ctx, p.as_ref())
        .unwrap_ready()
        .unwrap();
    match BlobExecutor::read_into(&sync_plan2, &ctx, 0, &mut stack_buf).unwrap() {
        ReadIntoOut::Filled(n) => assert_eq!(&stack_buf[..n], b"original_disk_content_via_iocp"),
        ReadIntoOut::Pending(_) => panic!("SyncLocal must stay sync!"),
    }
    drop(sync_plan2);

    // 4. Sync Sink deletes `/note.txt` (Memory Whiteout) -> Async Sink immediately sees NotFound!
    block_on_iocp(winfsp_overlay.delete(&ctx, p.as_ref(), DeleteKind::FileOnly)).unwrap();
    assert_eq!(
        block_on_iocp(webdav_overlay.lookup(&ctx, p.as_ref()))
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );

    drop(winfsp_overlay);
    drop(webdav_overlay);
    drop(reactor);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn filter_blocks_os_junk_prefix_and_filtered_writes() {
    let mem = Arc::new(MemFs::new(999));
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/keep.txt").unwrap().as_ref(),
            b"ok".to_vec(),
        )
        .unwrap();
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/._apple").unwrap().as_ref(),
            b"junk".to_vec(),
        )
        .unwrap();
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/.DS_Store").unwrap().as_ref(),
            b"junk".to_vec(),
        )
        .unwrap();

    let filtered = FilterNode::new(mem, vec![], vec![], true, false);
    let ctx = IoCtx::default();

    let entries = filtered
        .list(&ctx, VfsPathRef::ROOT, None)
        .unwrap_ready()
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].canonical_name.as_ref(), "keep.txt");

    let err_kind = match filtered
        .open_mutable(
            &ctx,
            VfsPath::parse_posix("/._hidden").unwrap().as_ref(),
            CreateDisposition::CreateNew,
            true,
        )
        .unwrap_ready()
    {
        Err(e) => e.kind(),
        Ok(_) => panic!("expected NotFound for filtered path"),
    };
    assert_eq!(err_kind, VfsErrorKind::NotFound);
    let (_, h) = filtered
        .open_mutable(
            &ctx,
            VfsPath::parse_posix("/allowed.txt").unwrap().as_ref(),
            CreateDisposition::CreateNew,
            true,
        )
        .unwrap_ready()
        .unwrap();
    h.write_slice(&ctx, WriteOffset::At(0), b"hi")
        .unwrap_ready()
        .unwrap();
}

#[test]
fn filter_glob_and_regex_whitelist_and_blacklist() {
    use anymount_ops::FilterRules;

    let mem = Arc::new(MemFs::new(71));
    for p in [
        "/assets/icon_01.png",
        "/assets/icon_02.jpg",
        "/assets/temp_03.png",
        "/build/output.png",
        "/docs/readme.md",
        "/docs/draft.tmp",
    ] {
        mem.state()
            .insert_file(VfsPath::parse_posix(p).unwrap().as_ref(), b"x".to_vec())
            .unwrap();
    }

    // Include only *.png or *.md, exclude `build/**`, `*.tmp`, and regex `^temp_`
    let rules = FilterRules {
        exclude_globs: vec!["build/**".to_string(), "*.tmp".to_string()],
        include_globs: vec!["*.png".to_string()],
        exclude_regex: vec!["^temp_".to_string()],
        include_regex: vec![r"\.md$".to_string()],
        ..Default::default()
    };
    let filtered = FilterNode::try_from_rules(mem, rules).unwrap();
    let ctx = IoCtx::default();

    // `/assets` lists only `icon_01.png` (`icon_02.jpg` not included, `temp_03.png` excluded by regex)
    let assets = filtered
        .list(&ctx, VfsPath::parse_posix("/assets").unwrap().as_ref(), None)
        .unwrap_ready()
        .unwrap();
    let asset_names: Vec<&str> = assets.iter().map(|m| m.canonical_name.as_ref()).collect();
    assert_eq!(asset_names, vec!["icon_01.png"]);

    // `/docs` lists only `readme.md`
    let docs = filtered
        .list(&ctx, VfsPath::parse_posix("/docs").unwrap().as_ref(), None)
        .unwrap_ready()
        .unwrap();
    let doc_names: Vec<&str> = docs.iter().map(|m| m.canonical_name.as_ref()).collect();
    assert_eq!(doc_names, vec!["readme.md"]);

    // `/build/output.png` is blocked by `build/**`
    assert_eq!(
        filtered
            .lookup(
                &ctx,
                VfsPath::parse_posix("/build/output.png").unwrap().as_ref()
            )
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    // `/assets/icon_02.jpg` is blocked by include whitelist on direct open_read too
    assert_eq!(
        filtered
            .open_read(
                &ctx,
                VfsPath::parse_posix("/assets/icon_02.jpg").unwrap().as_ref()
            )
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    // Invalid regex fails upfront validation
    assert!(
        FilterNode::validate_rules(&FilterRules {
            exclude_regex: vec!["[unclosed".to_string()],
            ..Default::default()
        })
        .is_err()
    );
}
