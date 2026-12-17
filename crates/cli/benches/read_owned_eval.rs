//! Empirical A/B benchmark measuring `BlobExecutor::read_owned` (async event-loop sink path:
//! WebDAV `dav-server` & Linux `fuse3`, both of which consume `bytes::Bytes`) across 5 realistic
//! scenarios:
//! 1. `Memory` blob (4 MiB @ 64 KiB / 4 KiB, empty kernel chain)
//! 2. `BlockCache` hot hit (4 MiB @ 64 KiB / 4 KiB, empty kernel chain)
//! 3. `BlockCache` hot hit + `XorRepeatingKeyKernel` (CoW check when buffer is shared)
//! 4. Unique-owner `BlobReader` (simulating IOCP / UnixAsync / Flate) + `XorRepeatingKeyKernel`
//!    (checks `Bytes::try_into_mut()` zero-copy fast path)
//! 5. Real `LocalSource` (warm OS Page Cache) with & without `BlockCache` (4 MiB @ 64 KiB / 4 KiB)

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::time::Duration;

use anymount_core::{
    BlobExecutor, BlobMeta, BlobPlan, BlobReader, Capabilities, CaseSemantics, FsNode, IoCtx,
    LogicalRange, MaybeAsync, Mutability, NodeKey, NodeKind, NodeMeta, SinkExecModel, Timestamps,
    VfsPath, VfsPathRef, VfsResult, XorRepeatingKeyKernel,
};
use anymount_op_cache::{BlockCacheNode, BlockCachePool};
use anymount_source_local::{LocalConfig, LocalSource};
use bytes::Bytes;
use criterion::{BenchmarkId, Criterion, Throughput};

const SIZE_4M: usize = 4 * 1024 * 1024;
const XOR_KEY: [u8; 4] = [0xDE, 0xAD, 0xBE, 0xEF];

// Toggleable global allocation counter (disabled during Criterion timing loops).
struct CountingAlloc;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);
static PEAK_LIVE: AtomicIsize = AtomicIsize::new(0);

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && TRACKING.load(Ordering::Relaxed) {
            let sz = layout.size();
            ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(sz as u64, Ordering::Relaxed);
            let now = LIVE_BYTES.fetch_add(sz as isize, Ordering::Relaxed) + sz as isize;
            PEAK_LIVE.fetch_max(now, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if TRACKING.load(Ordering::Relaxed) {
            LIVE_BYTES.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let out = unsafe { System.realloc(ptr, layout, new_size) };
        if !out.is_null() && TRACKING.load(Ordering::Relaxed) {
            ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
            let delta = new_size as isize - layout.size() as isize;
            let now = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
            PEAK_LIVE.fetch_max(now, Ordering::Relaxed);
        }
        out
    }
}

fn measure_allocs<T>(f: impl FnOnce() -> T) -> (T, u64, u64, usize) {
    ALLOC_CALLS.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    LIVE_BYTES.store(0, Ordering::SeqCst);
    PEAK_LIVE.store(0, Ordering::SeqCst);
    TRACKING.store(true, Ordering::SeqCst);
    let val = f();
    TRACKING.store(false, Ordering::SeqCst);
    (
        val,
        ALLOC_CALLS.load(Ordering::SeqCst),
        ALLOC_BYTES.load(Ordering::SeqCst),
        PEAK_LIVE.load(Ordering::SeqCst).max(0) as usize,
    )
}

#[derive(Clone)]
struct SingleBlobNode {
    plan: BlobPlan,
    size: u64,
    key: NodeKey,
}

impl std::fmt::Debug for SingleBlobNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingleBlobNode").field("size", &self.size).finish()
    }
}

impl SingleBlobNode {
    fn new(plan: BlobPlan, size: u64, salt: u64) -> Arc<Self> {
        Arc::new(Self {
            plan,
            size,
            key: NodeKey::ROOT_SEED.derive(salt),
        })
    }

    fn meta(&self) -> NodeMeta {
        NodeMeta {
            key: self.key,
            canonical_name: Arc::from("data.bin"),
            kind: NodeKind::Blob(BlobMeta {
                size: Some(self.size),
                transform_hash: 0,
            }),
            timestamps: Timestamps::default(),
            readonly_attr: true,
            attrs: None,
        }
    }
}

impl FsNode for SingleBlobNode {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            mutability: Mutability::ReadOnly,
            case_semantics: CaseSemantics::CaseSensitive,
        }
    }
    fn lookup(&self, _ctx: &IoCtx, _path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        MaybeAsync::ready(Ok(self.meta()))
    }
    fn list(
        &self,
        _ctx: &IoCtx,
        _path: VfsPathRef<'_>,
        _limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        MaybeAsync::ready(Ok(vec![self.meta()]))
    }
    fn open_read(
        &self,
        _ctx: &IoCtx,
        _path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        MaybeAsync::ready(Ok((self.meta(), self.plan.clone())))
    }
    fn volume_space_hint(&self, _ctx: &IoCtx) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
        MaybeAsync::ready(None)
    }
}

/// Simulates a unique-owner async leaf (like `NtIocpLeaf` / `UnixAsyncLeaf` / `FlateStreamReader`)
/// that allocates one fresh buffer per read and returns it immediately (Ready fast path).
struct UniqueOwnedReader(Arc<[u8]>);

impl BlobReader for UniqueOwnedReader {
    fn read_owned(&self, _ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
        let s = (offset as usize).min(self.0.len());
        let e = s.saturating_add(len).min(self.0.len());
        MaybeAsync::ready(Ok(Bytes::from(self.0[s..e].to_vec())))
    }
}

/// Simulates what WebDAV (`dav-server`) and Linux FUSE3 (`fuse3`) actually do per read:
/// call `BlobExecutor::read_owned` and receive `bytes::Bytes` directly for the transport layer.
fn scan_read_owned_to_bytes(plan: &BlobPlan, total: usize, chunk_size: usize, ctx: &IoCtx) -> u64 {
    let mut off = 0usize;
    let mut checksum = 0u64;
    while off < total {
        let take = (total - off).min(chunk_size);
        let b: Bytes = futures_lite::future::block_on(BlobExecutor::read_owned(
            plan,
            ctx,
            off as u64,
            take,
        ))
        .unwrap();
        assert_eq!(b.len(), take);
        // Touch first and last byte to prevent dead-code elimination while modeling socket/FUSE send.
        checksum = checksum
            .wrapping_add(b[0] as u64)
            .wrapping_add(b[b.len() - 1] as u64);
        black_box(&b);
        off += b.len();
    }
    checksum
}

struct Fixtures {
    temp_dir: PathBuf,
    mem_plan: BlobPlan,
    cached_hot_plan: BlobPlan,
    cached_hot_xor_plan: BlobPlan,
    unique_xor_plan: BlobPlan,
    local_raw_plan: BlobPlan,
    local_cached_hot_plan: BlobPlan,
}

impl Fixtures {
    fn new() -> Self {
        let base = std::env::temp_dir();
        let temp_dir = base.join(format!("anymount_read_owned_eval_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).expect("create temp dir");

        let data: Vec<u8> = (0..SIZE_4M).map(|i| ((i * 131 + 17) & 0xFF) as u8).collect();
        fs::write(temp_dir.join("data_4m.bin"), &data).expect("write data file");

        let ctx = IoCtx::default();
        let data_bytes = Bytes::from(data);
        let data_arc: Arc<[u8]> = Arc::from(data_bytes.as_ref());
        let mem_plan = BlobPlan::from_memory(data_bytes);

        let xor_kernel = Arc::new(XorRepeatingKeyKernel::try_new(Arc::from(XOR_KEY.as_slice())).unwrap());

        let pool1 = BlockCachePool::try_new(16 * 1024 * 1024, 64 * 1024).unwrap();
        let cached_node = BlockCacheNode::new(SingleBlobNode::new(mem_plan.clone(), SIZE_4M as u64, 1), pool1);
        let (_, cached_hot_plan) =
            futures_lite::future::block_on(cached_node.open_read(&ctx, VfsPathRef::ROOT)).unwrap();
        // Warm cache completely
        scan_read_owned_to_bytes(&cached_hot_plan, SIZE_4M, 64 * 1024, &ctx);

        let cached_hot_xor_plan = cached_hot_plan.with_kernel(Arc::clone(&xor_kernel) as _);

        let unique_xor_plan = BlobPlan::from_reader(
            Arc::new(UniqueOwnedReader(Arc::clone(&data_arc))),
            LogicalRange::exact(0, SIZE_4M as u64),
        )
        .with_kernel(xor_kernel);

        let local = LocalSource::bind(
            LocalConfig {
                root: temp_dir.clone(),
                scope_tag: 2,
                writable: false,
                block_symlinks: false,
            },
            SinkExecModel::SyncThreadPool,
            #[cfg(windows)]
            None,
        )
        .expect("bind local");
        let (_, local_raw_plan) = futures_lite::future::block_on(local.open_read(
            &ctx,
            VfsPath::parse_posix("/data_4m.bin").unwrap().as_ref(),
        ))
        .unwrap();
        // Warm OS Page Cache
        scan_read_owned_to_bytes(&local_raw_plan, SIZE_4M, 64 * 1024, &ctx);

        let pool2 = BlockCachePool::try_new(16 * 1024 * 1024, 64 * 1024).unwrap();
        let local_cached_node =
            BlockCacheNode::new(SingleBlobNode::new(local_raw_plan.clone(), SIZE_4M as u64, 2), pool2);
        let (_, local_cached_hot_plan) =
            futures_lite::future::block_on(local_cached_node.open_read(&ctx, VfsPathRef::ROOT))
                .unwrap();
        scan_read_owned_to_bytes(&local_cached_hot_plan, SIZE_4M, 64 * 1024, &ctx);

        Self {
            temp_dir,
            mem_plan,
            cached_hot_plan,
            cached_hot_xor_plan,
            unique_xor_plan,
            local_raw_plan,
            local_cached_hot_plan,
        }
    }
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

fn run_diagnostics(fx: &Fixtures) {
    let ctx = IoCtx::default();
    println!("\n==================== READ_OWNED -> BYTES DIAGNOSTICS (4 MiB) ====================");
    println!(
        "{:<44} | {:>7} | {:>9} | {:>8}",
        "Scenario", "Allocs", "AllocMiB", "PeakKiB"
    );
    println!("{}", "-".repeat(78));

    let cases: &[(&str, &BlobPlan, usize)] = &[
        ("1. Memory (64KiB, no kernel)", &fx.mem_plan, 64 * 1024),
        ("1. Memory (4KiB, no kernel)", &fx.mem_plan, 4 * 1024),
        ("2. BlockCache Hot (64KiB, no kernel)", &fx.cached_hot_plan, 64 * 1024),
        ("2. BlockCache Hot (4KiB, no kernel)", &fx.cached_hot_plan, 4 * 1024),
        ("3. BlockCache Hot + XOR (64KiB, CoW)", &fx.cached_hot_xor_plan, 64 * 1024),
        ("3. BlockCache Hot + XOR (4KiB, CoW)", &fx.cached_hot_xor_plan, 4 * 1024),
        ("4. UniqueReader + XOR (64KiB, in-place)", &fx.unique_xor_plan, 64 * 1024),
        ("5. LocalFile Raw (64KiB, PageCache)", &fx.local_raw_plan, 64 * 1024),
        ("5. LocalFile + BlockCache Hot (4KiB)", &fx.local_cached_hot_plan, 4 * 1024),
    ];

    let mut plain_ref = None;
    let mut xor_ref = None;
    for &(label, plan, sz) in cases {
        let (ck, calls, bytes, peak) =
            measure_allocs(|| scan_read_owned_to_bytes(plan, SIZE_4M, sz, &ctx));
        if label.contains("+ XOR") {
            if let Some(prev) = xor_ref {
                if sz == 64 * 1024 {
                    assert_eq!(ck, prev, "XOR checksum mismatch in {label}");
                }
            } else if sz == 64 * 1024 {
                xor_ref = Some(ck);
            }
        } else if sz == 64 * 1024 {
            if let Some(prev) = plain_ref {
                assert_eq!(ck, prev, "plain checksum mismatch in {label}");
            } else {
                plain_ref = Some(ck);
            }
        }
        println!(
            "{:<44} | {:>7} | {:>9.2} | {:>8.1}",
            label,
            calls,
            bytes as f64 / (1024.0 * 1024.0),
            peak as f64 / 1024.0
        );
    }
    println!("=================================================================================\n");
}

fn bench_read_owned(c: &mut Criterion, fx: &Fixtures) {
    let ctx = IoCtx::default();
    let mut g = c.benchmark_group("read_owned_4MiB");
    g.throughput(Throughput::Bytes(SIZE_4M as u64));
    g.sample_size(25);
    g.warm_up_time(Duration::from_millis(500));
    g.measurement_time(Duration::from_secs(2));

    for &(label, sz) in &[("64KiB", 64 * 1024), ("4KiB", 4 * 1024)] {
        g.bench_with_input(BenchmarkId::new("1_memory_nokernel", label), &sz, |b, &sz| {
            b.iter(|| black_box(scan_read_owned_to_bytes(&fx.mem_plan, SIZE_4M, sz, &ctx)))
        });
        g.bench_with_input(BenchmarkId::new("2_blockcache_hot_nokernel", label), &sz, |b, &sz| {
            b.iter(|| black_box(scan_read_owned_to_bytes(&fx.cached_hot_plan, SIZE_4M, sz, &ctx)))
        });
        g.bench_with_input(BenchmarkId::new("3_blockcache_hot_xor_cow", label), &sz, |b, &sz| {
            b.iter(|| black_box(scan_read_owned_to_bytes(&fx.cached_hot_xor_plan, SIZE_4M, sz, &ctx)))
        });
        g.bench_with_input(BenchmarkId::new("4_unique_reader_xor", label), &sz, |b, &sz| {
            b.iter(|| black_box(scan_read_owned_to_bytes(&fx.unique_xor_plan, SIZE_4M, sz, &ctx)))
        });
        g.bench_with_input(BenchmarkId::new("5_localfile_raw", label), &sz, |b, &sz| {
            b.iter(|| black_box(scan_read_owned_to_bytes(&fx.local_raw_plan, SIZE_4M, sz, &ctx)))
        });
    }
    g.finish();
}

fn main() {
    let fx = Fixtures::new();
    run_diagnostics(&fx);

    let mut criterion = Criterion::default().configure_from_args();
    bench_read_owned(&mut criterion, &fx);
    criterion.final_summary();
}
