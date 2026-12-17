use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use anymount_archive::{ArchivePool, ArchiveRegistry, UnpackNode};
use anymount_core::{
    BlobExecutor, CreateDisposition, FsNode, IoCtx, ReadIntoOut, VfsErrorKind, VfsPath, VfsPathRef,
    WriteOffset,
};
use anymount_op_cache::{BlockCacheNode, BlockCachePool, MetaCacheNode, MetaCacheState};
use anymount_op_zip::ZipFormat;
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

fn deflate_raw(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, data, use_deflate) in entries {
        let lfh_offset = out.len() as u32;
        let (method, comp): (u16, Vec<u8>) = if use_deflate {
            (8, deflate_raw(data))
        } else {
            (0, data.to_vec())
        };
        let nb = name.as_bytes();
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(&comp);

        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(nb);
    }
    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn block_cache_eliminates_repeated_deflate_and_invalidates_on_write() {
    let ctx = IoCtx::default();
    let mem = Arc::new(MemFs::new(801));

    let payload: Vec<u8> = (0..24 * 1024).map(|i| ((i * 31 + 7) % 251) as u8).collect();
    let zip_bytes = build_zip(&[("big.bin", &payload, true)]);
    mem.state()
        .insert_file(VfsPath::parse_posix("/pack.zip").unwrap().as_ref(), zip_bytes)
        .unwrap();

    let reg = ArchiveRegistry::new().with_format(ZipFormat::new());
    let unpack = Arc::new(UnpackNode::from_registry(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        &reg,
        ArchivePool::new(1024 * 1024, 0),
        802,
    ));
    let pool = BlockCachePool::try_new(1024 * 1024, 32 * 1024).unwrap();
    let cached = BlockCacheNode::new(unpack as Arc<dyn FsNode>, Arc::clone(&pool));

    let (_, plan) = block_on_sync_future(cached.open_read(
        &ctx,
        VfsPath::parse_posix("/pack.zip/big.bin").unwrap().as_ref(),
    ))
    .unwrap();

    let mut reconstructed = Vec::new();
    for chunk_idx in 0..6u64 {
        let mut dst = [0u8; 4096];
        let ReadIntoOut::Filled(n) =
            BlobExecutor::read_into(&plan, &ctx, chunk_idx * 4096, &mut dst).unwrap()
        else {
            panic!("expected synchronous Filled on Memory/Sync upstream!");
        };
        assert_eq!(n, 4096);
        reconstructed.extend_from_slice(&dst);
    }
    assert_eq!(reconstructed, payload);
    assert_eq!(pool.misses(), 1, "DEFLATE entry must only be fetched/inflated ONCE");
    assert_eq!(pool.hits(), 5, "remaining 5 reads must hit BlockCachePool");

    mem.state()
        .insert_file(VfsPath::parse_posix("/mut.txt").unwrap().as_ref(), b"v1_old".to_vec())
        .unwrap();
    let rw_pool = BlockCachePool::try_new(64 * 1024, 4096).unwrap();
    let rw_cached = BlockCacheNode::new(mem as Arc<dyn FsNode>, Arc::clone(&rw_pool))
        .with_cache_passthrough(true);
    let p = VfsPath::parse_posix("/mut.txt").unwrap();

    let (_, p1) = rw_cached.open_read(&ctx, p.as_ref()).unwrap_ready().unwrap();
    assert_eq!(
        &BlobExecutor::read_owned(&p1, &ctx, 0, 16).unwrap_ready().unwrap()[..],
        b"v1_old"
    );
    assert_eq!(rw_pool.misses(), 1);

    let (_, h) = rw_cached
        .open_mutable(&ctx, p.as_ref(), CreateDisposition::TruncateExisting, true)
        .unwrap_ready()
        .unwrap();
    h.write_slice(&ctx, WriteOffset::At(0), b"v2_new")
        .unwrap_ready()
        .unwrap();

    let (_, p2) = rw_cached.open_read(&ctx, p.as_ref()).unwrap_ready().unwrap();
    assert_eq!(
        &BlobExecutor::read_owned(&p2, &ctx, 0, 16).unwrap_ready().unwrap()[..],
        b"v2_new"
    );
}

#[test]
fn meta_cache_warms_lookups_respects_ttl_and_invalidates_writes() {
    let ctx = IoCtx::default();
    let mem = Arc::new(MemFs::new(901));
    mem.state()
        .insert_file(VfsPath::parse_posix("/a.txt").unwrap().as_ref(), b"hello".to_vec())
        .unwrap();

    let state = MetaCacheState::new(Duration::from_secs(30), Some(Duration::from_secs(5)), 1024);
    let mc = MetaCacheNode::new(Arc::clone(&mem) as Arc<dyn FsNode>, Arc::clone(&state));

    let list1 = mc.list(&ctx, VfsPathRef::ROOT, None).unwrap_ready().unwrap();
    assert_eq!(list1.len(), 1);
    assert_eq!(state.misses(), 1);

    let meta_a = mc
        .lookup(&ctx, VfsPath::parse_posix("/a.txt").unwrap().as_ref())
        .unwrap_ready()
        .unwrap();
    assert_eq!(meta_a.canonical_name.as_ref(), "a.txt");
    assert_eq!(state.hits(), 1, "child lookup must be warmed by full list()");

    let list_lim = mc.list(&ctx, VfsPathRef::ROOT, Some(1)).unwrap_ready().unwrap();
    assert_eq!(list_lim.len(), 1);
    assert_eq!(state.hits(), 2);

    let missing_p = VfsPath::parse_posix("/nope.txt").unwrap();
    assert_eq!(
        mc.lookup(&ctx, missing_p.as_ref()).unwrap_ready().unwrap_err().kind(),
        VfsErrorKind::NotFound
    );
    let hits_before = state.hits();
    assert_eq!(
        mc.lookup(&ctx, missing_p.as_ref()).unwrap_ready().unwrap_err().kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(state.hits(), hits_before + 1, "negative NotFound must hit cache");

    let (_, h) = mc
        .open_mutable(&ctx, missing_p.as_ref(), CreateDisposition::CreateNew, true)
        .unwrap_ready()
        .unwrap();
    h.write_slice(&ctx, WriteOffset::At(0), b"created!")
        .unwrap_ready()
        .unwrap();

    let meta_new = mc.lookup(&ctx, missing_p.as_ref()).unwrap_ready().unwrap();
    assert_eq!(meta_new.blob_fingerprint().unwrap().size, Some(8));
    let list2 = mc.list(&ctx, VfsPathRef::ROOT, None).unwrap_ready().unwrap();
    assert_eq!(list2.len(), 2);
}

#[test]
fn block_cache_detaches_shared_parent_slices_and_shrinks_oversized_tails_while_keeping_hits_zero_copy()
{
    use anymount_core::{
        BlobMeta, BlobPlan, BlobReader, Bytes, Capabilities, CaseSemantics, LogicalRange,
        MaybeAsync, Mutability, NodeKey, NodeKind, NodeMeta, Timestamps, VfsResult,
    };

    #[derive(Debug)]
    struct StaticPlanNode {
        plan: BlobPlan,
        size: u64,
        key: NodeKey,
    }

    impl FsNode for StaticPlanNode {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                mutability: Mutability::ReadOnly,
                case_semantics: CaseSemantics::CaseSensitive,
            }
        }
        fn lookup(&self, _ctx: &IoCtx, _path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            MaybeAsync::ready(Ok(NodeMeta {
                key: self.key,
                canonical_name: Arc::from("blob.bin"),
                kind: NodeKind::Blob(BlobMeta {
                    size: Some(self.size),
                    transform_hash: 0,
                }),
                timestamps: Timestamps::default(),
                readonly_attr: true,
                attrs: None,
            }))
        }
        fn list(
            &self,
            _ctx: &IoCtx,
            _path: VfsPathRef<'_>,
            _limit: Option<usize>,
        ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
            MaybeAsync::ready(Ok(Vec::new()))
        }
        fn open_read(
            &self,
            _ctx: &IoCtx,
            _path: VfsPathRef<'_>,
        ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
            let meta = self.lookup(_ctx, _path).unwrap_ready().unwrap();
            MaybeAsync::ready(Ok((meta, self.plan.clone())))
        }
        fn volume_space_hint(
            &self,
            _ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            MaybeAsync::ready(None)
        }
    }

    let ctx = IoCtx::default();

    // 1. Shared parent Memory blob (128 KiB): caching one 4 KiB block must detach from the
    //    parent allocation (never pin 128 KiB for a 4 KiB entry), while subsequent hits must
    //    zero-copy slice directly from the cached 4 KiB block.
    let parent_vec: Vec<u8> = (0..128 * 1024).map(|i| (i & 0xFF) as u8).collect();
    let parent_bytes = Bytes::from(parent_vec);
    let parent_start = parent_bytes.as_ptr() as usize;
    let parent_end = parent_start + parent_bytes.len();
    let mem_node = Arc::new(StaticPlanNode {
        plan: BlobPlan::from_memory(parent_bytes),
        size: 128 * 1024,
        key: NodeKey::ROOT_SEED.derive(1001),
    });
    let pool = BlockCachePool::try_new(1024 * 1024, 4096).unwrap();
    let cached = BlockCacheNode::new(mem_node as Arc<dyn FsNode>, Arc::clone(&pool))
        .with_cache_passthrough(true);
    let (_, plan) = cached.open_read(&ctx, VfsPathRef::ROOT).unwrap_ready().unwrap();

    let b1 = BlobExecutor::read_owned(&plan, &ctx, 0, 4096).unwrap_ready().unwrap();
    let b1_ptr = b1.as_ptr() as usize;
    assert!(
        !(b1_ptr >= parent_start && b1_ptr < parent_end),
        "cached block must be detached so it does not pin the 128 KiB parent buffer"
    );
    let b2 = BlobExecutor::read_owned(&plan, &ctx, 16, 64).unwrap_ready().unwrap();
    assert_eq!(
        b2.as_ptr() as usize,
        b1_ptr + 16,
        "cache hit must zero-copy slice directly from the cached block"
    );
    assert_eq!(pool.misses(), 1);
    assert_eq!(pool.hits(), 1);

    // 2. Oversized short EOF tail returned via `read_owned` (e.g. 64 KiB `BytesMut` frozen at
    //    100 B): must be shrunk on miss so Moka's 100 B weigher does not pin a 64 KiB buffer.
    struct OversizedTailReader;
    impl BlobReader for OversizedTailReader {
        fn read_owned(&self, _ctx: &IoCtx, _offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
            let mut bm = anymount_core::BytesMut::with_capacity(len);
            bm.resize(100, 0xAB);
            assert!(bm.capacity() >= 64 * 1024);
            MaybeAsync::ready(Ok(bm.freeze()))
        }
    }
    let tail_node = Arc::new(StaticPlanNode {
        plan: BlobPlan::from_reader(Arc::new(OversizedTailReader), LogicalRange::FULL_LIVE),
        size: 100,
        key: NodeKey::ROOT_SEED.derive(1002),
    });
    let pool2 = BlockCachePool::try_new(1024 * 1024, 64 * 1024).unwrap();
    let cached_tail = BlockCacheNode::new(tail_node as Arc<dyn FsNode>, Arc::clone(&pool2));
    let (_, tail_plan) = cached_tail
        .open_read(&ctx, VfsPathRef::ROOT)
        .unwrap_ready()
        .unwrap();
    let tail_bytes = BlobExecutor::read_owned(&tail_plan, &ctx, 0, 100)
        .unwrap_ready()
        .unwrap();
    assert_eq!(tail_bytes.len(), 100);
    // Drop the pool & plan so `tail_bytes` becomes uniquely owned and verify exact capacity.
    drop(tail_plan);
    drop(cached_tail);
    drop(pool2);
    let bm = tail_bytes
        .try_into_mut()
        .expect("tail_bytes should be unique after dropping pool");
    assert!(
        bm.capacity() <= 1024,
        "oversized 64 KiB short tail was not shrunk on insert_bytes: capacity = {}",
        bm.capacity()
    );
}

#[test]
fn block_cache_bypasses_direct_passthrough_by_default_and_caches_transformed_or_compressed() {
    use anymount_core::{
        BlobMeta, BlobPlan, Capabilities, CaseSemantics, InPlaceKernel, MaybeAsync, Mutability,
        NodeKey, NodeKind, NodeMeta, Timestamps, VfsResult,
    };

    #[derive(Debug)]
    struct FlipByteKernel;
    impl InPlaceKernel for FlipByteKernel {
        fn name(&self) -> &'static str {
            "flip_byte"
        }
        fn apply(&self, _offset: u64, buf: &mut [u8]) {
            for b in buf {
                *b ^= 0x5A;
            }
        }
    }

    #[derive(Debug)]
    struct KernelPlanNode {
        plan: BlobPlan,
        size: u64,
        key: NodeKey,
    }
    impl FsNode for KernelPlanNode {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                mutability: Mutability::ReadOnly,
                case_semantics: CaseSemantics::CaseSensitive,
            }
        }
        fn lookup(&self, _ctx: &IoCtx, _path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            MaybeAsync::ready(Ok(NodeMeta {
                key: self.key,
                canonical_name: Arc::from("xored.bin"),
                kind: NodeKind::Blob(BlobMeta {
                    size: Some(self.size),
                    transform_hash: 42,
                }),
                timestamps: Timestamps::default(),
                readonly_attr: true,
                attrs: None,
            }))
        }
        fn list(
            &self,
            _ctx: &IoCtx,
            _path: VfsPathRef<'_>,
            _limit: Option<usize>,
        ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
            MaybeAsync::ready(Ok(Vec::new()))
        }
        fn open_read(
            &self,
            _ctx: &IoCtx,
            _path: VfsPathRef<'_>,
        ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
            let meta = self.lookup(_ctx, _path).unwrap_ready().unwrap();
            MaybeAsync::ready(Ok((meta, self.plan.clone())))
        }
        fn volume_space_hint(
            &self,
            _ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            MaybeAsync::ready(None)
        }
    }

    let ctx = IoCtx::default();
    let mem = Arc::new(MemFs::new(1101));
    let raw_payload: Vec<u8> = (0..16 * 1024).map(|i| (i % 251) as u8).collect();
    let zip_bytes = build_zip(&[("stored.bin", &raw_payload, false), ("deflate.bin", &raw_payload, true)]);
    mem.state()
        .insert_file(VfsPath::parse_posix("/plain.bin").unwrap().as_ref(), raw_payload.clone())
        .unwrap();
    mem.state()
        .insert_file(VfsPath::parse_posix("/mix.zip").unwrap().as_ref(), zip_bytes)
        .unwrap();

    let reg = ArchiveRegistry::new().with_format(ZipFormat::new());
    let unpack = Arc::new(UnpackNode::from_registry(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        &reg,
        ArchivePool::new(1024 * 1024, 0),
        1102,
    ));
    let pool = BlockCachePool::try_new(1024 * 1024, 16 * 1024).unwrap();
    let cached = BlockCacheNode::new(unpack as Arc<dyn FsNode>, Arc::clone(&pool));

    // Plain MemFs file and stored ZIP entry are direct passthrough -> bypassed by default.
    let (_, plain_plan) = block_on_sync_future(cached.open_read(
        &ctx,
        VfsPath::parse_posix("/plain.bin").unwrap().as_ref(),
    ))
    .unwrap();
    assert!(plain_plan.is_direct_passthrough());
    let mut dst = vec![0u8; 4096];
    BlobExecutor::read_into(&plain_plan, &ctx, 0, &mut dst).unwrap();
    assert_eq!(&dst[..], &raw_payload[..4096]);

    let (_, stored_plan) = block_on_sync_future(cached.open_read(
        &ctx,
        VfsPath::parse_posix("/mix.zip/stored.bin").unwrap().as_ref(),
    ))
    .unwrap();
    assert!(stored_plan.is_direct_passthrough());
    BlobExecutor::read_into(&stored_plan, &ctx, 0, &mut dst).unwrap();
    assert_eq!(&dst[..], &raw_payload[..4096]);
    assert_eq!(pool.misses(), 0, "direct passthrough plans must bypass BlockCache by default");
    assert_eq!(pool.hits(), 0);

    // DEFLATE ZIP entry is NOT direct passthrough -> cached!
    let (_, deflate_plan) = block_on_sync_future(cached.open_read(
        &ctx,
        VfsPath::parse_posix("/mix.zip/deflate.bin").unwrap().as_ref(),
    ))
    .unwrap();
    assert!(!deflate_plan.is_direct_passthrough());
    BlobExecutor::read_into(&deflate_plan, &ctx, 0, &mut dst).unwrap();
    BlobExecutor::read_into(&deflate_plan, &ctx, 4096, &mut dst).unwrap();
    assert_eq!(pool.misses(), 1);
    assert_eq!(pool.hits(), 1);

    // Kernel-wrapped plan (e.g. XOR) is NOT direct passthrough -> cached!
    let xored_plan = BlobPlan::from_memory(raw_payload).with_kernel(Arc::new(FlipByteKernel));
    assert!(!xored_plan.is_direct_passthrough());
    let kernel_node = Arc::new(KernelPlanNode {
        plan: xored_plan,
        size: 16 * 1024,
        key: NodeKey::ROOT_SEED.derive(1103),
    });
    let kpool = BlockCachePool::try_new(1024 * 1024, 16 * 1024).unwrap();
    let kcached = BlockCacheNode::new(kernel_node as Arc<dyn FsNode>, Arc::clone(&kpool));
    let (_, kp) = kcached.open_read(&ctx, VfsPathRef::ROOT).unwrap_ready().unwrap();
    BlobExecutor::read_into(&kp, &ctx, 0, &mut dst).unwrap();
    BlobExecutor::read_into(&kp, &ctx, 4096, &mut dst).unwrap();
    assert_eq!(kpool.misses(), 1);
    assert_eq!(kpool.hits(), 1);
}

#[test]
fn block_cache_lru_admits_full_working_set_and_coalesces_concurrent_sync_misses() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anymount_core::{
        BlobMeta, BlobPlan, BlobReader, Bytes, Capabilities, CaseSemantics, LogicalRange,
        MaybeAsync, Mutability, NodeKey, NodeKind, NodeMeta, Timestamps, VfsResult,
    };

    struct SlowCountingReader {
        reads: Arc<AtomicUsize>,
        barrier_on_first: Option<Arc<Barrier>>,
        delay: Duration,
    }
    impl BlobReader for SlowCountingReader {
        fn read_owned(&self, _ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if let Some(ref b) = self.barrier_on_first {
                let _ = b.wait();
            }
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            let block_idx = (offset / 4096) as u8;
            MaybeAsync::ready(Ok(Bytes::from(vec![block_idx; len])))
        }
        fn read_into(&self, _ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            let block_idx = (offset / 4096) as u8;
            dst.fill(block_idx);
            Ok(ReadIntoOut::Filled(dst.len()))
        }
    }

    #[derive(Debug)]
    struct ReaderNode {
        plan: BlobPlan,
        size: u64,
        key: NodeKey,
    }
    impl FsNode for ReaderNode {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                mutability: Mutability::ReadOnly,
                case_semantics: CaseSemantics::CaseSensitive,
            }
        }
        fn lookup(&self, _ctx: &IoCtx, _path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            MaybeAsync::ready(Ok(NodeMeta {
                key: self.key,
                canonical_name: Arc::from("data.bin"),
                kind: NodeKind::Blob(BlobMeta {
                    size: Some(self.size),
                    transform_hash: 0,
                }),
                timestamps: Timestamps::default(),
                readonly_attr: true,
                attrs: None,
            }))
        }
        fn list(
            &self,
            _ctx: &IoCtx,
            _path: VfsPathRef<'_>,
            _limit: Option<usize>,
        ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
            MaybeAsync::ready(Ok(Vec::new()))
        }
        fn open_read(
            &self,
            _ctx: &IoCtx,
            _path: VfsPathRef<'_>,
        ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
            let meta = self.lookup(_ctx, _path).unwrap_ready().unwrap();
            MaybeAsync::ready(Ok((meta, self.plan.clone())))
        }
        fn volume_space_hint(
            &self,
            _ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            MaybeAsync::ready(None)
        }
    }

    let ctx = IoCtx::default();

    // 1. Pure LRU must immediately admit a 200-block sweep fitting inside a 256-block budget
    //    so pass 2 achieves 100% cache hits (W-TinyLFU's 1% window previously rejected ~98%).
    let lru_reads = Arc::new(AtomicUsize::new(0));
    let lru_reader = Arc::new(SlowCountingReader {
        reads: Arc::clone(&lru_reads),
        barrier_on_first: None,
        delay: Duration::ZERO,
    });
    let lru_node = Arc::new(ReaderNode {
        plan: BlobPlan::from_reader(lru_reader, LogicalRange::FULL_LIVE),
        size: 256 * 4096,
        key: NodeKey::ROOT_SEED.derive(1201),
    });
    let lru_pool = BlockCachePool::try_new(256 * 4096, 4096).unwrap();
    let lru_cached = BlockCacheNode::new(lru_node as Arc<dyn FsNode>, Arc::clone(&lru_pool));
    let (_, lru_plan) = lru_cached.open_read(&ctx, VfsPathRef::ROOT).unwrap_ready().unwrap();

    let mut dst = [0u8; 4096];
    for blk in 0..200u64 {
        BlobExecutor::read_into(&lru_plan, &ctx, blk * 4096, &mut dst).unwrap();
        assert_eq!(dst[0], blk as u8);
    }
    assert_eq!(lru_pool.misses(), 200);
    assert_eq!(lru_reads.load(Ordering::SeqCst), 200);

    for blk in 0..200u64 {
        BlobExecutor::read_into(&lru_plan, &ctx, blk * 4096, &mut dst).unwrap();
        assert_eq!(dst[0], blk as u8);
    }
    assert_eq!(lru_pool.hits(), 200, "all 200 blocks must hit on pass 2 under LRU");
    assert_eq!(lru_pool.misses(), 200);
    assert_eq!(lru_reads.load(Ordering::SeqCst), 200);

    // 2. Concurrent sync misses on the same block must coalesce to a single upstream fetch.
    let sf_reads = Arc::new(AtomicUsize::new(0));
    let sf_reader = Arc::new(SlowCountingReader {
        reads: Arc::clone(&sf_reads),
        barrier_on_first: None,
        delay: Duration::from_millis(30),
    });
    let sf_node = Arc::new(ReaderNode {
        plan: BlobPlan::from_reader(sf_reader, LogicalRange::FULL_LIVE),
        size: 16 * 4096,
        key: NodeKey::ROOT_SEED.derive(1202),
    });
    let sf_pool = BlockCachePool::try_new(64 * 4096, 4096).unwrap();
    let sf_cached = BlockCacheNode::new(sf_node as Arc<dyn FsNode>, Arc::clone(&sf_pool));
    let (_, sf_plan) = sf_cached.open_read(&ctx, VfsPathRef::ROOT).unwrap_ready().unwrap();

    let start = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let plan = sf_plan.clone();
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                let ctx = IoCtx::default();
                let mut buf = [0u8; 4096];
                start.wait();
                BlobExecutor::read_into(&plan, &ctx, 3 * 4096, &mut buf).unwrap();
                assert_eq!(buf[0], 3);
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(
        sf_reads.load(Ordering::SeqCst),
        1,
        "8 concurrent sync misses on the same block must coalesce into 1 upstream fetch"
    );
    assert_eq!(sf_pool.misses(), 1);
    assert_eq!(sf_pool.hits(), 7);
}

#[test]
fn meta_cache_case_insensitive_hits_and_invalidates_across_case_variants() {
    use anymount_core::{
        BlobPlan, Capabilities, CaseSemantics, DeleteKind, MaybeAsync, NodeMeta, VfsResult,
    };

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
        fn delete(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            kind: DeleteKind,
        ) -> MaybeAsync<VfsResult<()>> {
            let lower = VfsPath::parse_posix(&path.as_str().to_lowercase()).unwrap();
            self.0.delete(ctx, lower.as_ref(), kind)
        }
        fn volume_space_hint(
            &self,
            ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            self.0.volume_space_hint(ctx)
        }
    }

    let mem = Arc::new(MemFs::new(1301));
    mem.state()
        .insert_file(VfsPath::parse_posix("/dir/foo.txt").unwrap().as_ref(), b"v1".to_vec())
        .unwrap();

    let state = MetaCacheState::new(Duration::from_secs(30), Some(Duration::from_secs(5)), 1024);
    let mc = MetaCacheNode::new(Arc::new(CiMem(mem)), Arc::clone(&state));
    let ctx = IoCtx::default();

    // List with `/Dir` warms lookup under folded key -> `/DIR/FOO.TXT` hits cache!
    let listed = mc
        .list(&ctx, VfsPath::parse_posix("/Dir").unwrap().as_ref(), None)
        .unwrap_ready()
        .unwrap();
    assert_eq!(listed.len(), 1);
    let hits_before = state.hits();
    assert!(
        mc.lookup(&ctx, VfsPath::parse_posix("/DIR/FOO.TXT").unwrap().as_ref())
            .unwrap_ready()
            .is_ok()
    );
    assert_eq!(state.hits(), hits_before + 1);

    // Delete via different case `/dir/Foo.Txt` MUST invalidate cached `/DIR/FOO.TXT`!
    mc.delete(
        &ctx,
        VfsPath::parse_posix("/dir/Foo.Txt").unwrap().as_ref(),
        DeleteKind::FileOnly,
    )
    .unwrap_ready()
    .unwrap();
    assert_eq!(
        mc.lookup(&ctx, VfsPath::parse_posix("/DIR/FOO.TXT").unwrap().as_ref())
            .unwrap_ready()
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound,
        "case-variant delete must invalidate cached lookup"
    );
}
