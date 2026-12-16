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
