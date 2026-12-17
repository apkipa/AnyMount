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
        fn volume_space_hint(
            &self,
            ctx: &IoCtx,
        ) -> anymount_core::MaybeAsync<Option<anymount_core::VolumeSpace>> {
            self.0.volume_space_hint(ctx)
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
    use anymount_core::{DeleteKind, PathMatcherSpec, PathRule};
    use anymount_ops::{FilterRulePatch, FilterRules};

    let mem = Arc::new(MemFs::new(71));
    for p in [
        "/README.txt",
        "/sub/README.txt",
        "/assets/icon_01.png",
        "/assets/icon_02.jpg",
        "/assets/temp_03.png",
        "/assets/deep/nested.png",
        "/build/output.png",
        "/private/secret.txt",
        "/docs/readme.md",
        "/docs/draft.tmp",
    ] {
        mem.state()
            .insert_file(VfsPath::parse_posix(p).unwrap().as_ref(), b"x".to_vec())
            .unwrap();
    }

    // 1. Uniform path rules: ordered cascading allow/deny + standard .gitignore anchoring +
    //    automatic ancestor-dir reachability (note: `/assets` is NOT listed explicitly!) +
    //    literal_separator(true) + full-path regex + write-op enforcement.
    let rules = FilterRules {
        default_allow: Some(false),
        rules: vec![
            PathRule {
                matcher: PathMatcherSpec::from_globs([
                    "/README.txt",
                    "/assets/*.png",
                    "/docs/",
                ]),
                patch: FilterRulePatch { allow: true },
            },
            PathRule {
                matcher: PathMatcherSpec::from_globs(["*.tmp"])
                    .with_regexes([r"^/assets/temp_"]),
                patch: FilterRulePatch { allow: false },
            },
        ],
        exclude_globs: vec!["/build/".to_string()],
        ..Default::default()
    };
    let filtered = FilterNode::try_from_rules(Arc::clone(&mem) as Arc<dyn FsNode>, rules).unwrap();
    let ctx = IoCtx::default();

    // Root lists only matched entries: NO `/private`, NO `/build`, NO `/sub` empty-dir leakage!
    let root = filtered
        .list(&ctx, VfsPathRef::ROOT, None)
        .unwrap_ready()
        .unwrap();
    let mut root_names: Vec<&str> = root.iter().map(|m| m.canonical_name.as_ref()).collect();
    root_names.sort_unstable();
    assert_eq!(root_names, vec!["README.txt", "assets", "docs"]);

    // Leading `/` anchors `/README.txt` to root ONLY (never `/sub/README.txt`).
    assert!(
        filtered
            .lookup(&ctx, VfsPath::parse_posix("/README.txt").unwrap().as_ref())
            .unwrap_ready()
            .is_ok()
    );
    assert_eq!(
        filtered
            .lookup(&ctx, VfsPath::parse_posix("/sub/README.txt").unwrap().as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );

    // `/assets/*.png` uses literal_separator(true): matches `icon_01.png`, NOT `deep/nested.png`,
    // and `/assets/temp_03.png` is denied by full-path regex `^/assets/temp_`.
    let assets = filtered
        .list(&ctx, VfsPath::parse_posix("/assets").unwrap().as_ref(), None)
        .unwrap_ready()
        .unwrap();
    let asset_names: Vec<&str> = assets.iter().map(|m| m.canonical_name.as_ref()).collect();
    assert_eq!(asset_names, vec!["icon_01.png"]);
    assert_eq!(
        filtered
            .lookup(
                &ctx,
                VfsPath::parse_posix("/assets/deep/nested.png").unwrap().as_ref()
            )
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );

    // Visible directory returns `IsADirectory` on `open_read` (consistent with `lookup`!).
    assert_eq!(
        filtered
            .open_read(&ctx, VfsPath::parse_posix("/assets").unwrap().as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::IsADirectory
    );

    // `/docs/` trailing slash matches `/docs` and subtree, minus `*.tmp`.
    let docs = filtered
        .list(&ctx, VfsPath::parse_posix("/docs").unwrap().as_ref(), None)
        .unwrap_ready()
        .unwrap();
    let doc_names: Vec<&str> = docs.iter().map(|m| m.canonical_name.as_ref()).collect();
    assert_eq!(doc_names, vec!["readme.md"]);

    // Hidden files are blocked uniformly on `open_read`, `delete`, `check_deletable`, and `rename`!
    let hidden = VfsPath::parse_posix("/assets/icon_02.jpg").unwrap();
    assert_eq!(
        filtered
            .open_read(&ctx, hidden.as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        filtered
            .check_deletable(&ctx, hidden.as_ref(), DeleteKind::FileOnly)
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        filtered
            .delete(&ctx, hidden.as_ref(), DeleteKind::FileOnly)
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        filtered
            .rename(
                &ctx,
                hidden.as_ref(),
                VfsPath::parse_posix("/assets/renamed.png").unwrap().as_ref(),
                true
            )
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    // Underlying file must still exist untouched!
    assert!(mem.lookup(&ctx, hidden.as_ref()).unwrap_ready().is_ok());

    // Invalid regex fails upfront validation.
    assert!(
        FilterNode::validate_rules(&FilterRules {
            exclude_regex: vec!["[unclosed".to_string()],
            ..Default::default()
        })
        .is_err()
    );

    // 2. `include_globs = ["/assets/*.png"]` exposes ONLY `/assets` (as DirOnly) and matching
    //    files, hiding unrelated dirs (`/private`, `/sub`, `/assets/deep`) and non-matching files.
    let inc_dir = FilterNode::try_from_rules(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        FilterRules {
            include_globs: vec!["/assets/*.png".to_string()],
            ..Default::default()
        },
    )
    .unwrap();
    let inc_root: Vec<String> = inc_dir
        .list(&ctx, VfsPathRef::ROOT, None)
        .unwrap_ready()
        .unwrap()
        .into_iter()
        .map(|m| m.canonical_name.to_string())
        .collect();
    assert_eq!(inc_root, vec!["assets"]);
    assert!(
        inc_dir
            .lookup(&ctx, VfsPath::parse_posix("/assets").unwrap().as_ref())
            .unwrap_ready()
            .unwrap()
            .is_dir()
    );
    assert_eq!(
        inc_dir
            .open_read(&ctx, VfsPath::parse_posix("/assets").unwrap().as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::IsADirectory
    );
    let mut inc_assets: Vec<String> = inc_dir
        .list(&ctx, VfsPath::parse_posix("/assets").unwrap().as_ref(), None)
        .unwrap_ready()
        .unwrap()
        .into_iter()
        .map(|m| m.canonical_name.to_string())
        .collect();
    inc_assets.sort_unstable();
    assert_eq!(inc_assets, vec!["icon_01.png", "temp_03.png"]);
    assert_eq!(
        inc_dir
            .lookup(&ctx, VfsPath::parse_posix("/assets/deep").unwrap().as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        inc_dir
            .lookup(&ctx, VfsPath::parse_posix("/private").unwrap().as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );

    // 3. Bare `include_globs = ["*.png"]` traverses dirs (`DirOnly`) while hiding non-`.png`
    //    files across ALL verbs (lookup, list, open_read, open_mutable, delete, rename, attrs).
    let inc_bare = FilterNode::try_from_rules(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        FilterRules {
            include_globs: vec!["*.png".to_string()],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        inc_bare
            .lookup(
                &ctx,
                VfsPath::parse_posix("/assets/deep/nested.png").unwrap().as_ref()
            )
            .unwrap_ready()
            .is_ok()
    );
    let hidden_jpg = VfsPath::parse_posix("/assets/icon_02.jpg").unwrap();
    assert_eq!(
        inc_bare
            .lookup(&ctx, hidden_jpg.as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        inc_bare
            .list(&ctx, hidden_jpg.as_ref(), None)
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        inc_bare
            .open_read(&ctx, hidden_jpg.as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        inc_bare
            .delete(&ctx, hidden_jpg.as_ref(), DeleteKind::FileOnly)
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        inc_bare
            .set_basic_attrs(
                &ctx,
                hidden_jpg.as_ref(),
                anymount_core::BasicAttrPatch::default()
            )
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    // Cannot smuggle hidden file out OR rename visible file into hidden name!
    assert_eq!(
        inc_bare
            .rename(
                &ctx,
                hidden_jpg.as_ref(),
                VfsPath::parse_posix("/assets/smuggled.png").unwrap().as_ref(),
                true
            )
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        inc_bare
            .rename(
                &ctx,
                VfsPath::parse_posix("/assets/icon_01.png").unwrap().as_ref(),
                VfsPath::parse_posix("/assets/downgraded.jpg").unwrap().as_ref(),
                true
            )
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );

    // 4. Root-anchored leaf `include_globs = ["/README.txt"]` hides all subdirs and `/sub/README.txt`.
    let inc_root_file = FilterNode::try_from_rules(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        FilterRules {
            include_globs: vec!["/README.txt".to_string()],
            ..Default::default()
        },
    )
    .unwrap();
    let root_only: Vec<String> = inc_root_file
        .list(&ctx, VfsPathRef::ROOT, None)
        .unwrap_ready()
        .unwrap()
        .into_iter()
        .map(|m| m.canonical_name.to_string())
        .collect();
    assert_eq!(root_only, vec!["README.txt"]);

    // 5. Ordered rules precedence:
    //    (a) later explicit `allow = false` on `/assets/` overrides earlier `allow = true` on `/assets/*.png`;
    let later_deny = FilterNode::try_from_rules(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        FilterRules {
            default_allow: Some(false),
            rules: vec![
                PathRule {
                    matcher: PathMatcherSpec::from_globs(["/assets/*.png"]),
                    patch: FilterRulePatch { allow: true },
                },
                PathRule {
                    matcher: PathMatcherSpec::from_globs(["/assets/"]),
                    patch: FilterRulePatch { allow: false },
                },
            ],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        later_deny
            .lookup(&ctx, VfsPath::parse_posix("/assets").unwrap().as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        later_deny
            .lookup(&ctx, VfsPath::parse_posix("/assets/icon_01.png").unwrap().as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );

    //    (b) later `allow = true` re-opens ancestor dir of `/private/` as `DirOnly` without
    //        leaking sibling `/private/secret.txt`;
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/private/public.txt").unwrap().as_ref(),
            b"ok".to_vec(),
        )
        .unwrap();
    let reopen = FilterNode::try_from_rules(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        FilterRules {
            default_allow: Some(true),
            rules: vec![
                PathRule {
                    matcher: PathMatcherSpec::from_globs(["/private/"]),
                    patch: FilterRulePatch { allow: false },
                },
                PathRule {
                    matcher: PathMatcherSpec::from_globs(["/private/public.txt"]),
                    patch: FilterRulePatch { allow: true },
                },
            ],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        reopen
            .lookup(&ctx, VfsPath::parse_posix("/private").unwrap().as_ref())
            .unwrap_ready()
            .unwrap()
            .is_dir()
    );
    let priv_entries: Vec<String> = reopen
        .list(&ctx, VfsPath::parse_posix("/private").unwrap().as_ref(), None)
        .unwrap_ready()
        .unwrap()
        .into_iter()
        .map(|m| m.canonical_name.to_string())
        .collect();
    assert_eq!(priv_entries, vec!["public.txt"]);

    //    (c) denying `/private` (without trailing `/`) also blocks `/private/secret.txt`, AND
    //        re-allowing `/private/public.txt` after denying `/private` must NOT resurrect sibling
    //        `/private/secret.txt` on either `lookup` or `list`!
    let deny_dir_no_slash = FilterNode::try_from_rules(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        FilterRules {
            default_allow: Some(true),
            rules: vec![PathRule {
                matcher: PathMatcherSpec::from_globs(["/private"]),
                patch: FilterRulePatch { allow: false },
            }],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        deny_dir_no_slash
            .lookup(&ctx, VfsPath::parse_posix("/private/secret.txt").unwrap().as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );

    let deny_no_slash_reopen = FilterNode::try_from_rules(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        FilterRules {
            default_allow: Some(true),
            rules: vec![
                PathRule {
                    matcher: PathMatcherSpec::from_globs(["/private"]),
                    patch: FilterRulePatch { allow: false },
                },
                PathRule {
                    matcher: PathMatcherSpec::from_globs(["/private/public.txt"]),
                    patch: FilterRulePatch { allow: true },
                },
            ],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        deny_no_slash_reopen
            .lookup(&ctx, VfsPath::parse_posix("/private").unwrap().as_ref())
            .unwrap_ready()
            .unwrap()
            .is_dir()
    );
    assert!(
        deny_no_slash_reopen
            .lookup(&ctx, VfsPath::parse_posix("/private/public.txt").unwrap().as_ref())
            .unwrap_ready()
            .is_ok()
    );
    assert_eq!(
        deny_no_slash_reopen
            .lookup(&ctx, VfsPath::parse_posix("/private/secret.txt").unwrap().as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    let reopened_entries: Vec<String> = deny_no_slash_reopen
        .list(&ctx, VfsPath::parse_posix("/private").unwrap().as_ref(), None)
        .unwrap_ready()
        .unwrap()
        .into_iter()
        .map(|m| m.canonical_name.to_string())
        .collect();
    assert_eq!(reopened_entries, vec!["public.txt"]);

    // 6. Escaped literal `exclude_names` containing glob metacharacters (`[`, `]`) works on Windows!
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/music/[Album A].rar")
                .unwrap()
                .as_ref(),
            b"rar".to_vec(),
        )
        .unwrap();
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/music/keep.flac").unwrap().as_ref(),
            b"flac".to_vec(),
        )
        .unwrap();
    let esc_filter = FilterNode::new(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        vec!["[Album A].rar".to_string()],
        vec![],
        false,
        false,
    );
    let music_entries: Vec<String> = esc_filter
        .list(&ctx, VfsPath::parse_posix("/music").unwrap().as_ref(), None)
        .unwrap_ready()
        .unwrap()
        .into_iter()
        .map(|m| m.canonical_name.to_string())
        .collect();
    assert_eq!(music_entries, vec!["keep.flac"]);
    assert_eq!(
        esc_filter
            .lookup(
                &ctx,
                VfsPath::parse_posix("/music/[Album A].rar")
                    .unwrap()
                    .as_ref()
            )
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
}

#[test]
fn operators_propagate_volume_space_hint_with_read_only_and_combine_semantics() {
    use anymount_ops::{
        CombineNode, NameSanitizerConfig, NameSanitizerNode, ReadOnlyNode, SubRangeNode, XorNode,
    };

    futures_lite::future::block_on(async {
        let ctx = IoCtx::default();
        let small = Arc::new(MemFs::from_state(anymount_source_memfs::MemFsState::new(
            1001,
            Some(4096),
        )));
        let big = Arc::new(MemFs::from_state(anymount_source_memfs::MemFsState::new(
            1002,
            Some(16384),
        )));
        big.state()
            .insert_file(VfsPath::parse_posix("/a.bin").unwrap().as_ref(), vec![0u8; 1024])
            .unwrap();

        let big_space = big.volume_space_hint(&ctx).await.unwrap();
        assert_eq!(big_space.total_bytes, 16384);
        assert_eq!(big_space.free_bytes, 15360);

        // Read-only single-upstream operators preserve `total_bytes` and zero `free`/`available`.
        let ro = ReadOnlyNode::new(Arc::clone(&big) as Arc<dyn FsNode>);
        let ro_space = ro.volume_space_hint(&ctx).await.unwrap();
        assert_eq!(ro_space.total_bytes, 16384);
        assert_eq!(ro_space.free_bytes, 0);
        assert_eq!(ro_space.available_bytes, 0);

        let xor = XorNode::try_new(
            Arc::clone(&big) as Arc<dyn FsNode>,
            Arc::from([0xAAu8]),
            10,
            None,
            false,
        )
        .unwrap();
        assert_eq!(xor.volume_space_hint(&ctx).await, Some(ro_space));

        let sub = SubRangeNode::new(
            Arc::clone(&big) as Arc<dyn FsNode>,
            anymount_core::LogicalRange::exact(0, 512),
            11,
        );
        assert_eq!(sub.volume_space_hint(&ctx).await, Some(ro_space));

        let san = NameSanitizerNode::new(
            Arc::clone(&big) as Arc<dyn FsNode>,
            NameSanitizerConfig::default(),
            12,
        );
        assert_eq!(san.volume_space_hint(&ctx).await, Some(ro_space));

        // Read-only overlay (no upper) preserves first layer's total with 0 free.
        let ro_overlay = OverlayNode::try_new(
            vec![Arc::clone(&big) as Arc<dyn FsNode>],
            None,
            OverlayState::new(),
            WhiteoutMode::None,
            CasePolicy::Shadow,
            13,
        )
        .unwrap();
        assert_eq!(ro_overlay.volume_space_hint(&ctx).await, Some(ro_space));

        // Combine with 1 writable branch (`/rw`) and 1 read-only branch (`/ro`) reports `/rw`'s space.
        let comb_mixed = CombineNode::try_new(
            vec![
                (
                    VfsPath::parse_posix("/rw").unwrap(),
                    Arc::clone(&small) as Arc<dyn FsNode>,
                    20,
                ),
                (
                    VfsPath::parse_posix("/ro").unwrap(),
                    Arc::new(ro.clone()) as Arc<dyn FsNode>,
                    21,
                ),
            ],
            22,
        )
        .unwrap();
        let comb_mixed_space = comb_mixed.volume_space_hint(&ctx).await.unwrap();
        assert_eq!(comb_mixed_space.total_bytes, 4096);
        assert_eq!(comb_mixed_space.free_bytes, 4096);

        // Combine with 2 writable branches picks the one with largest available_bytes (never double-counting).
        let comb_two_rw = CombineNode::try_new(
            vec![
                (
                    VfsPath::parse_posix("/a").unwrap(),
                    Arc::clone(&small) as Arc<dyn FsNode>,
                    23,
                ),
                (
                    VfsPath::parse_posix("/b").unwrap(),
                    Arc::clone(&big) as Arc<dyn FsNode>,
                    24,
                ),
            ],
            25,
        )
        .unwrap();
        assert_eq!(comb_two_rw.volume_space_hint(&ctx).await, Some(big_space));

        // Combine with read-only root (`/`) and writable sub-mount (`/mods`) still reports `/mods`'s space.
        let comb_ro_root_rw_child = CombineNode::try_new(
            vec![
                (
                    VfsPath::root(),
                    Arc::new(ro.clone()) as Arc<dyn FsNode>,
                    29,
                ),
                (
                    VfsPath::parse_posix("/mods").unwrap(),
                    Arc::clone(&small) as Arc<dyn FsNode>,
                    30,
                ),
            ],
            31,
        )
        .unwrap();
        let ro_root_space = comb_ro_root_rw_child.volume_space_hint(&ctx).await.unwrap();
        assert_eq!(ro_root_space.total_bytes, 4096);
        assert_eq!(ro_root_space.free_bytes, 4096);

        // Combine with all read-only branches picks largest total_bytes with 0 free.
        let comb_all_ro = CombineNode::try_new(
            vec![
                (
                    VfsPath::parse_posix("/a").unwrap(),
                    Arc::new(ReadOnlyNode::new(small as Arc<dyn FsNode>)) as Arc<dyn FsNode>,
                    26,
                ),
                (
                    VfsPath::parse_posix("/b").unwrap(),
                    Arc::new(ro) as Arc<dyn FsNode>,
                    27,
                ),
            ],
            28,
        )
        .unwrap();
        assert_eq!(comb_all_ro.volume_space_hint(&ctx).await, Some(ro_space));
    });
}

#[test]
fn xor_per_path_rules_cascade_and_transform_hash_isolation() {
    use anymount_graph::{GraphRegistry, LogicalGraph, StatefulRegistry};

    futures_lite::future::block_on(async {
        let mut reg = GraphRegistry::new();
        anymount_source_memfs::register(&mut reg);
        anymount_ops::register(&mut reg);

        let toml = r#"
[nodes.mem]
type = "memfs"

[nodes.dec]
type = "xor"
input = "mem"
enabled = false

[[nodes.dec.rules]]
match = "/game_a/**/*.dat"
key_hex = "A55A"

[[nodes.dec.rules]]
match = "/game_b/**/*.dat"
key_hex = "DEADBEEF"

[[nodes.dec.rules]]
match = "plain.dat"
enabled = false
"#;
        let graph = LogicalGraph::from_toml_str(toml, &reg).expect("parse xor rules TOML");
        let state = StatefulRegistry::new();
        let node = graph
            .compile_node(
                "dec",
                anymount_core::SinkExecModel::SyncThreadPool,
                &reg,
                &state,
            )
            .expect("compile xor node");

        let xor_bytes = |data: &[u8], key: &[u8]| -> Vec<u8> {
            data.iter()
                .enumerate()
                .map(|(i, b)| b ^ key[i % key.len()])
                .collect()
        };

        let mem_state: Arc<anymount_source_memfs::MemFsState> =
            state.get_or_init_arc("mem", || unreachable!());
        mem_state
            .insert_file(
                VfsPath::parse_posix("/game_a/sub/a.dat").unwrap().as_ref(),
                xor_bytes(b"GAME_A_PLAIN", &[0xA5, 0x5A]),
            )
            .unwrap();
        mem_state
            .insert_file(
                VfsPath::parse_posix("/game_b/b.dat").unwrap().as_ref(),
                xor_bytes(b"GAME_B_PLAIN", &[0xDE, 0xAD, 0xBE, 0xEF]),
            )
            .unwrap();
        mem_state
            .insert_file(
                VfsPath::parse_posix("/game_a/sub/plain.dat").unwrap().as_ref(),
                b"UNTOUCHED_BY_CASCADE".to_vec(),
            )
            .unwrap();
        mem_state
            .insert_file(
                VfsPath::parse_posix("/other.dat").unwrap().as_ref(),
                b"DEFAULT_DISABLED".to_vec(),
            )
            .unwrap();

        let ctx = IoCtx::default();
        let (m_a, p_a) = node
            .open_read(&ctx, VfsPath::parse_posix("/game_a/sub/a.dat").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(
            &BlobExecutor::read_owned(&p_a, &ctx, 0, 64).await.unwrap()[..],
            b"GAME_A_PLAIN"
        );

        let (m_b, p_b) = node
            .open_read(&ctx, VfsPath::parse_posix("/game_b/b.dat").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(
            &BlobExecutor::read_owned(&p_b, &ctx, 0, 64).await.unwrap()[..],
            b"GAME_B_PLAIN"
        );

        // Distinct per-path keys produce distinct transform hashes for downstream caches!
        assert_ne!(
            m_a.blob_fingerprint().unwrap().transform_hash,
            m_b.blob_fingerprint().unwrap().transform_hash
        );

        // Later rule `plain.dat` with `enabled = false` overrides `/game_a/**/*.dat`!
        let (m_plain, p_plain) = node
            .open_read(
                &ctx,
                VfsPath::parse_posix("/game_a/sub/plain.dat").unwrap().as_ref(),
            )
            .await
            .unwrap();
        assert_eq!(
            &BlobExecutor::read_owned(&p_plain, &ctx, 0, 64).await.unwrap()[..],
            b"UNTOUCHED_BY_CASCADE"
        );
        assert_eq!(m_plain.blob_fingerprint().unwrap().transform_hash, 0);

        // Default `enabled = false` leaves unmatched files untouched!
        let (_, p_other) = node
            .open_read(&ctx, VfsPath::parse_posix("/other.dat").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(
            &BlobExecutor::read_owned(&p_other, &ctx, 0, 64).await.unwrap()[..],
            b"DEFAULT_DISABLED"
        );
    });
}

#[test]
fn combine_respects_case_insensitive_mount_prefixes_and_shadowing() {
    use anymount_core::{BlobPlan, Capabilities, CaseSemantics, MaybeAsync, NodeMeta, VfsResult};
    use anymount_ops::CombineNode;

    struct CiMem(Arc<MemFs>);
    impl FsNode for CiMem {
        fn capabilities(&self) -> Capabilities {
            let mut c = self.0.capabilities();
            c.case_semantics = CaseSemantics::CaseInsensitive;
            c
        }
        fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            let lower = VfsPath::parse_posix(&path.as_str().to_lowercase()).unwrap();
            self.0.lookup(ctx, lower.as_ref())
        }
        fn list(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            limit: Option<usize>,
        ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
            let lower = VfsPath::parse_posix(&path.as_str().to_lowercase()).unwrap();
            self.0.list(ctx, lower.as_ref(), limit)
        }
        fn open_read(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
        ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
            let lower = VfsPath::parse_posix(&path.as_str().to_lowercase()).unwrap();
            self.0.open_read(ctx, lower.as_ref())
        }
        fn volume_space_hint(
            &self,
            ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            self.0.volume_space_hint(ctx)
        }
    }

    let root_mem = Arc::new(MemFs::new(501));
    root_mem
        .state()
        .insert_file(VfsPath::parse_posix("/games/old.txt").unwrap().as_ref(), b"OLD".to_vec())
        .unwrap();
    let games_mem = Arc::new(MemFs::new(502));
    games_mem
        .state()
        .insert_file(VfsPath::parse_posix("/new.txt").unwrap().as_ref(), b"NEW".to_vec())
        .unwrap();

    // Case-colliding mountpoints `/Games` and `/games` must be rejected!
    assert!(
        CombineNode::try_new(
            vec![
                (
                    VfsPath::parse_posix("/Games").unwrap(),
                    Arc::new(CiMem(Arc::clone(&games_mem))),
                    1
                ),
                (
                    VfsPath::parse_posix("/games").unwrap(),
                    Arc::new(CiMem(Arc::clone(&games_mem))),
                    2
                ),
            ],
            500,
        )
        .is_err()
    );

    let combine = CombineNode::try_new(
        vec![
            (VfsPath::root(), Arc::new(CiMem(root_mem)), 10),
            (VfsPath::parse_posix("/Games").unwrap(), Arc::new(CiMem(games_mem)), 20),
        ],
        503,
    )
    .unwrap();
    let ctx = IoCtx::default();

    // Lookup with mismatched case `/games` resolves to `/Games` and preserves canonical name.
    let m = combine
        .lookup(&ctx, VfsPath::parse_posix("/games").unwrap().as_ref())
        .unwrap_ready()
        .unwrap();
    assert_eq!(m.canonical_name.as_ref(), "Games");

    // Open with mismatched case `/GAMES/NEW.TXT` routes to `/Games` branch.
    let (_, plan) = combine
        .open_read(&ctx, VfsPath::parse_posix("/GAMES/NEW.TXT").unwrap().as_ref())
        .unwrap_ready()
        .unwrap();
    assert_eq!(
        &BlobExecutor::read_owned(&plan, &ctx, 0, 16)
            .unwrap_ready()
            .unwrap()[..],
        b"NEW"
    );

    // Root listing shadows lower `/games` with mount `/Games` (only 1 entry, no duplicate).
    let root_entries = combine
        .list(&ctx, VfsPathRef::ROOT, None)
        .unwrap_ready()
        .unwrap();
    assert_eq!(root_entries.len(), 1);
    assert_eq!(root_entries[0].canonical_name.as_ref(), "Games");
}

#[cfg(windows)]
#[test]
fn local_source_rejects_ntfs_ads_colon_streams() {
    use anymount_core::SinkExecModel;
    use anymount_source_local::{LocalConfig, LocalSource};

    let root = std::env::temp_dir().join(format!("anymount_ads_guard_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("secret.txt"), b"SENSITIVE").unwrap();

    let src = LocalSource::bind(
        LocalConfig {
            root: root.clone(),
            scope_tag: 77,
            writable: false,
            block_symlinks: false,
        },
        SinkExecModel::SyncThreadPool,
        None,
    )
    .unwrap();
    let ctx = IoCtx::default();

    for bad in ["/secret.txt::$DATA", "/secret.txt:Zone.Identifier"] {
        let p = VfsPath::parse_posix(bad).unwrap();
        assert_eq!(
            src.lookup(&ctx, p.as_ref())
                .unwrap_ready()
                .unwrap_err()
                .kind(),
            VfsErrorKind::InvalidPath,
            "lookup must reject NTFS ADS stream '{bad}'"
        );
        assert_eq!(
            src.open_read(&ctx, p.as_ref())
                .unwrap_ready()
                .unwrap_err()
                .kind(),
            VfsErrorKind::InvalidPath,
            "open_read must reject NTFS ADS stream '{bad}'"
        );
    }

    drop(src);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn xor_suffix_filter_gates_directory_key_override_and_disable_rules() {
    use anymount_core::{PathMatcherSpec, PathRule};
    use anymount_ops::{XorNode, XorPolicyPatch};

    let mem = Arc::new(MemFs::new(611));
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/base.enc").unwrap().as_ref(),
            vec![0x01 ^ 0xAA, 0x02 ^ 0xAA],
        )
        .unwrap();
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/plain.enc").unwrap().as_ref(),
            b"SKIPPED".to_vec(),
        )
        .unwrap();
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/game_b/data.enc").unwrap().as_ref(),
            vec![0x10 ^ 0x55, 0x20 ^ 0x55],
        )
        .unwrap();
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/game_b/readme.txt").unwrap().as_ref(),
            b"UNTOUCHED".to_vec(),
        )
        .unwrap();

    let xor = XorNode::try_new_with_rules(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        true,
        Some(Arc::from([0xAAu8])),
        612,
        Some(Arc::from(".enc")),
        false,
        vec![
            PathRule {
                matcher: PathMatcherSpec::from_globs(["/game_b/"]),
                patch: XorPolicyPatch::from_key(None, Some(Arc::from([0x55u8])), 612).unwrap(),
            },
            PathRule {
                matcher: PathMatcherSpec::from_globs(["plain.enc"]),
                patch: XorPolicyPatch {
                    enabled: Some(false),
                    kernel: None,
                },
            },
        ],
    )
    .unwrap();
    let ctx = IoCtx::default();

    let (_, base_plan) = xor
        .open_read(&ctx, VfsPath::parse_posix("/base.enc").unwrap().as_ref())
        .unwrap_ready()
        .unwrap();
    assert_eq!(
        &BlobExecutor::read_owned(&base_plan, &ctx, 0, 8)
            .unwrap_ready()
            .unwrap()[..],
        &[0x01, 0x02]
    );

    let (_, skipped_plan) = xor
        .open_read(&ctx, VfsPath::parse_posix("/plain.enc").unwrap().as_ref())
        .unwrap_ready()
        .unwrap();
    assert_eq!(
        &BlobExecutor::read_owned(&skipped_plan, &ctx, 0, 16)
            .unwrap_ready()
            .unwrap()[..],
        b"SKIPPED"
    );

    // `/game_b/data.enc` matches both `suffix = ".enc"` and `/game_b/` key override -> XOR 0x55.
    let (_, game_b_enc) = xor
        .open_read(&ctx, VfsPath::parse_posix("/game_b/data.enc").unwrap().as_ref())
        .unwrap_ready()
        .unwrap();
    assert_eq!(
        &BlobExecutor::read_owned(&game_b_enc, &ctx, 0, 8)
            .unwrap_ready()
            .unwrap()[..],
        &[0x10, 0x20]
    );

    // `/game_b/readme.txt` does NOT end in `.enc` -> must stay untouched (never corrupted by `/game_b/` rule!).
    let (readme_meta, readme_plan) = xor
        .open_read(
            &ctx,
            VfsPath::parse_posix("/game_b/readme.txt").unwrap().as_ref(),
        )
        .unwrap_ready()
        .unwrap();
    assert_eq!(
        &BlobExecutor::read_owned(&readme_plan, &ctx, 0, 16)
            .unwrap_ready()
            .unwrap()[..],
        b"UNTOUCHED"
    );
    assert_eq!(readme_meta.blob_fingerprint().unwrap().transform_hash, 0);

    let listed = xor
        .list(&ctx, VfsPath::parse_posix("/game_b").unwrap().as_ref(), None)
        .unwrap_ready()
        .unwrap();
    let listed_enc = listed
        .iter()
        .find(|m| m.canonical_name.as_ref() == "data.enc")
        .unwrap();
    let looked_enc = xor
        .lookup(&ctx, VfsPath::parse_posix("/game_b/data.enc").unwrap().as_ref())
        .unwrap_ready()
        .unwrap();
    assert_eq!(listed_enc.blob_fingerprint(), looked_enc.blob_fingerprint());
}

#[test]
fn overlay_guards_stage_dir_across_all_verbs_and_case_folding() {
    use anymount_core::{BlobPlan, MaybeAsync, NodeMeta, VfsResult};

    #[derive(Debug)]
    struct MixedWritableMem(Arc<MemFs>);
    impl FsNode for MixedWritableMem {
        fn capabilities(&self) -> anymount_core::Capabilities {
            anymount_core::Capabilities {
                mutability: anymount_core::Mutability::Writable,
                case_semantics: anymount_core::CaseSemantics::Mixed,
            }
        }
        fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            self.0.lookup(ctx, path)
        }
        fn list(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            limit: Option<usize>,
        ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
            self.0.list(ctx, path, limit)
        }
        fn open_read(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
        ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
            self.0.open_read(ctx, path)
        }
        fn volume_space_hint(
            &self,
            ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            self.0.volume_space_hint(ctx)
        }
        fn open_mutable(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            disposition: CreateDisposition,
            read_access: bool,
        ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn anymount_core::MutableBlobHandle>)>> {
            self.0.open_mutable(ctx, path, disposition, read_access)
        }
        fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            self.0.create_dir(ctx, path)
        }
        fn check_deletable(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            kind: DeleteKind,
        ) -> MaybeAsync<VfsResult<()>> {
            self.0.check_deletable(ctx, path, kind)
        }
        fn delete(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            kind: DeleteKind,
        ) -> MaybeAsync<VfsResult<()>> {
            self.0.delete(ctx, path, kind)
        }
        fn rename(
            &self,
            ctx: &IoCtx,
            from: VfsPathRef<'_>,
            to: VfsPathRef<'_>,
            replace_if_exists: bool,
        ) -> MaybeAsync<VfsResult<()>> {
            self.0.rename(ctx, from, to, replace_if_exists)
        }
        fn set_basic_attrs(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            patch: anymount_core::BasicAttrPatch,
        ) -> MaybeAsync<VfsResult<()>> {
            self.0.set_basic_attrs(ctx, path, patch)
        }
    }

    let lower = Arc::new(MemFs::new(701));
    lower
        .state()
        .insert_file(VfsPath::parse_posix("/a.txt").unwrap().as_ref(), b"A".to_vec())
        .unwrap();
    let upper = Arc::new(MixedWritableMem(Arc::new(MemFs::new(702))));
    let overlay = OverlayNode::try_new(
        vec![lower as Arc<dyn FsNode>],
        Some(upper as Arc<dyn FsNode>),
        OverlayState::new(),
        WhiteoutMode::Memory,
        CasePolicy::Shadow,
        703,
    )
    .unwrap();
    let ctx = IoCtx::default();

    // Mixed/case-insensitive upper: both lowercase and uppercase stage paths must be blocked!
    for p_str in ["/.anymount-stage", "/.ANYMOUNT-STAGE/cu_1"] {
        let p = VfsPath::parse_posix(p_str).unwrap();
        assert_eq!(
            overlay.lookup(&ctx, p.as_ref()).unwrap_ready().unwrap_err().kind(),
            VfsErrorKind::NotFound
        );
        assert_eq!(
            futures_lite::future::block_on(overlay.list(&ctx, p.as_ref(), None))
                .unwrap_err()
                .kind(),
            VfsErrorKind::NotFound
        );
        assert_eq!(
            overlay.open_read(&ctx, p.as_ref()).unwrap_ready().unwrap_err().kind(),
            VfsErrorKind::NotFound
        );
        let open_mut_err = match overlay
            .open_mutable(&ctx, p.as_ref(), CreateDisposition::CreateNew, true)
            .unwrap_ready()
        {
            Err(e) => e.kind(),
            Ok(_) => panic!("expected PermissionDenied for {p_str}"),
        };
        assert_eq!(open_mut_err, VfsErrorKind::PermissionDenied);
        assert_eq!(
            overlay.create_dir(&ctx, p.as_ref()).unwrap_ready().unwrap_err().kind(),
            VfsErrorKind::PermissionDenied
        );
        assert_eq!(
            overlay
                .check_deletable(&ctx, p.as_ref(), DeleteKind::Any)
                .unwrap_ready()
                .unwrap_err()
                .kind(),
            VfsErrorKind::PermissionDenied
        );
        assert_eq!(
            overlay
                .delete(&ctx, p.as_ref(), DeleteKind::Any)
                .unwrap_ready()
                .unwrap_err()
                .kind(),
            VfsErrorKind::PermissionDenied
        );
        assert_eq!(
            overlay
                .rename(&ctx, VfsPath::parse_posix("/a.txt").unwrap().as_ref(), p.as_ref(), true)
                .unwrap_ready()
                .unwrap_err()
                .kind(),
            VfsErrorKind::PermissionDenied
        );
        assert_eq!(
            overlay
                .set_basic_attrs(&ctx, p.as_ref(), anymount_core::BasicAttrPatch::default())
                .unwrap_ready()
                .unwrap_err()
                .kind(),
            VfsErrorKind::PermissionDenied
        );
    }
}

#[cfg(windows)]
#[test]
fn local_source_sync_and_async_iocp_both_report_direct_passthrough() {
    use anymount_core::SinkExecModel;
    use anymount_source_local::{IocpReactor, LocalConfig, LocalSource};

    let root = std::env::temp_dir().join(format!("anymount_passthrough_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("sample.bin"), b"0123456789").unwrap();

    let reactor = IocpReactor::new().unwrap();
    let sync_src = LocalSource::bind(
        LocalConfig {
            root: root.clone(),
            scope_tag: 81,
            writable: false,
            block_symlinks: false,
        },
        SinkExecModel::SyncThreadPool,
        None,
    )
    .unwrap();
    let async_src = LocalSource::bind(
        LocalConfig {
            root: root.clone(),
            scope_tag: 82,
            writable: false,
            block_symlinks: false,
        },
        SinkExecModel::AsyncEventLoop,
        Some(Arc::clone(&reactor)),
    )
    .unwrap();

    let ctx = IoCtx::default();
    let p = VfsPath::parse_posix("/sample.bin").unwrap();
    let (_, sync_plan) = sync_src.open_read(&ctx, p.as_ref()).unwrap_ready().unwrap();
    let (_, async_plan) = futures_lite::future::block_on(async_src.open_read(&ctx, p.as_ref())).unwrap();

    assert!(sync_plan.is_direct_passthrough());
    assert!(
        async_plan.is_direct_passthrough(),
        "Windows NtIocpLeaf is OS page-cached and must match NtSyncLeaf passthrough behavior"
    );

    drop(sync_plan);
    drop(async_plan);
    drop(sync_src);
    drop(async_src);
    drop(reactor);
    let _ = std::fs::remove_dir_all(&root);
}
