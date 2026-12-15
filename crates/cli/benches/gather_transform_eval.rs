//! Real-world evaluation benchmark comparing `Native`, `GatherTransform` (naive vs aligned),
//! `GatherTransform + BlockCacheNode`, and custom stateful `SyncBlobLeaf` / concurrent
//! `AsyncBlobLeaf` across three realistic non-1:1 workloads:
//!
//! 1. **2D GPU Texture De-Swizzle** (1024x1024 RGBA8 = 4 MiB, 16x16 Morton Z-order tiles;
//!    both in-memory and real OS Page Cache `LocalSource` file, across 4 KiB / 16 KiB / 64 KiB reads).
//! 2. **Planar RGB -> Interleaved RGB24** (1024x1024x3 = 3 MiB from 3 separate 1 MiB planes;
//!    both sync 64 KiB scan and simulated 2 ms-RTT async remote source).
//! 3. **Seekable Chunked Zlib Container** (Unreal/Unity `.pak` style: 4 MiB = 64 x 64 KiB
//!    independent zlib frames; 64 KiB aligned vs 4 KiB sub-block sequential reads).
//!
//! Before running Criterion release timing, prints an exact deterministic accounting table of
//! upstream read calls, read amplification, heap allocations, total allocated bytes, and peak
//! live heap bytes (verified byte-for-byte against native reference outputs).

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::hint::black_box;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anymount_core::{
    AsyncBlobLeaf, BlobExecutor, BlobMeta, BlobPlan, Capabilities, CaseSemantics, FsNode,
    GatherRead, GatherTransform, IoCtx, LogicalRange, MaybeAsync, Mutability, NodeKey, NodeKind,
    NodeMeta, ReadIntoOut, ReadSpan, SinkExecModel, SyncBlobLeaf, Timestamps, VfsError,
    VfsPathRef, VfsResult,
};
use anymount_op_cache::{BlockCacheNode, BlockCachePool};
use anymount_source_local::{LocalConfig, LocalSource};
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;

// ============================================================================
// Toggleable Global Allocation Counter (disabled during Criterion timing loops)
// ============================================================================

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

#[derive(Debug, Clone, Copy)]
struct AllocStats {
    calls: u64,
    bytes: u64,
    peak_live: usize,
}

fn measure_allocs<T>(f: impl FnOnce() -> T) -> (T, AllocStats) {
    ALLOC_CALLS.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    LIVE_BYTES.store(0, Ordering::SeqCst);
    PEAK_LIVE.store(0, Ordering::SeqCst);
    TRACKING.store(true, Ordering::SeqCst);
    let val = f();
    TRACKING.store(false, Ordering::SeqCst);
    let stats = AllocStats {
        calls: ALLOC_CALLS.load(Ordering::SeqCst),
        bytes: ALLOC_BYTES.load(Ordering::SeqCst),
        peak_live: PEAK_LIVE.load(Ordering::SeqCst).max(0) as usize,
    };
    (val, stats)
}

// ============================================================================
// Counting Upstream Leaf & Single-Blob FsNode (for real BlockCacheNode wrapping)
// ============================================================================

struct CountingLeaf {
    inner: BlobPlan,
    reads: AtomicU64,
    bytes: AtomicU64,
}

impl CountingLeaf {
    fn new(inner: BlobPlan) -> Arc<Self> {
        Arc::new(Self {
            inner,
            reads: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        })
    }

    fn reset(&self) {
        self.reads.store(0, Ordering::Relaxed);
        self.bytes.store(0, Ordering::Relaxed);
    }

    fn snapshot(&self) -> (u64, u64) {
        (
            self.reads.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
        )
    }

    fn into_plan(self: &Arc<Self>, len: u64) -> BlobPlan {
        let leaf: Arc<dyn SyncBlobLeaf> = Arc::<Self>::clone(self);
        BlobPlan::from_sync_leaf(leaf, LogicalRange::exact(0, len))
    }
}

impl SyncBlobLeaf for CountingLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
        let n = read_plan_sync(&self.inner, ctx, offset, dst)?;
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

#[derive(Clone)]
struct SingleBlobNode {
    plan: BlobPlan,
    size: u64,
    key: NodeKey,
}

impl std::fmt::Debug for SingleBlobNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingleBlobNode")
            .field("size", &self.size)
            .finish()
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
            canonical_name: Arc::from("blob.bin"),
            kind: NodeKind::Blob(BlobMeta {
                size: Some(self.size),
                transform_hash: 0,
            }),
            timestamps: Timestamps::default(),
            readonly_attr: true,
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
}

fn wrap_block_cache(plan: BlobPlan, size: u64, block_size: usize, budget: usize, salt: u64) -> BlobPlan {
    let pool = BlockCachePool::try_new(budget, block_size).expect("valid block cache pool");
    let node = BlockCacheNode::new(SingleBlobNode::new(plan, size, salt), pool);
    let ctx = IoCtx::default();
    let (_, cached_plan) = futures_lite::future::block_on(
        node.open_read(&ctx, VfsPathRef::ROOT),
    )
    .expect("open cached");
    cached_plan
}

fn read_plan_sync(plan: &BlobPlan, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
    match BlobExecutor::read_into(plan, ctx, offset, dst)? {
        ReadIntoOut::Filled(n) => Ok(n),
        ReadIntoOut::Pending(fut) => {
            let bytes = futures_lite::future::block_on(fut)?;
            let n = bytes.len().min(dst.len());
            dst[..n].copy_from_slice(&bytes[..n]);
            Ok(n)
        }
    }
}

fn scan_plan_chunks(plan: &BlobPlan, total: usize, chunk_size: usize, ctx: &IoCtx, out: &mut [u8]) {
    let mut off = 0usize;
    while off < total {
        let take = (total - off).min(chunk_size);
        let n = read_plan_sync(plan, ctx, off as u64, &mut out[off..off + take]).unwrap();
        assert_eq!(n, take);
        off += n;
    }
}

// ============================================================================
// Workload 1: 2D GPU Texture De-Swizzle (1024x1024 RGBA8, 16x16 Morton Tiles)
// ============================================================================

const TEX_W: usize = 1024;
const TEX_H: usize = 1024;
const TEX_BPP: usize = 4;
const TILE_DIM: usize = 16;
const TILE_PIXELS: usize = TILE_DIM * TILE_DIM; // 256
const TILE_BYTES: usize = TILE_PIXELS * TEX_BPP; // 1024 B (1 KiB)
const TILES_X: usize = TEX_W / TILE_DIM; // 64
const ROW_BYTES: usize = TEX_W * TEX_BPP; // 4096 B (4 KiB)
const BAND_BYTES: usize = TILE_DIM * ROW_BYTES; // 64 KiB (16 rows = 64 tiles)
const TEX_BYTES: usize = TEX_W * TEX_H * TEX_BPP; // 4 MiB

#[inline]
const fn morton16(lx: usize, ly: usize) -> usize {
    let x = (lx | (lx << 2)) & 0x33;
    let x = (x | (x << 1)) & 0x55;
    let y = (ly | (ly << 2)) & 0x33;
    let y = (y | (y << 1)) & 0x55;
    x | (y << 1)
}

/// Precomputed Morton index for every `(ly, lx)` in a 16x16 tile (`[ly * 16 + lx] -> morton_idx`).
const MORTON_16X16_LUT: [u8; TILE_PIXELS] = {
    let mut lut = [0u8; TILE_PIXELS];
    let mut y = 0;
    while y < TILE_DIM {
        let mut x = 0;
        while x < TILE_DIM {
            lut[y * TILE_DIM + x] = morton16(x, y) as u8;
            x += 1;
        }
        y += 1;
    }
    lut
};

fn build_morton_texture() -> (Vec<u8>, Vec<u8>) {
    let mut linear = vec![0u8; TEX_BYTES];
    let mut swizzled = vec![0u8; TEX_BYTES];
    for y in 0..TEX_H {
        for x in 0..TEX_W {
            let px = [
                (x.wrapping_mul(3) ^ y) as u8,
                (y.wrapping_mul(5) ^ (x >> 2)) as u8,
                ((x + y) & 0xFF) as u8,
                0xFF,
            ];
            let lin_off = (y * TEX_W + x) * TEX_BPP;
            linear[lin_off..lin_off + 4].copy_from_slice(&px);

            let tx = x / TILE_DIM;
            let ty = y / TILE_DIM;
            let lx = x % TILE_DIM;
            let ly = y % TILE_DIM;
            let tile_idx = ty * TILES_X + tx;
            let m = MORTON_16X16_LUT[ly * TILE_DIM + lx] as usize;
            let swz_off = tile_idx * TILE_BYTES + m * TEX_BPP;
            swizzled[swz_off..swz_off + 4].copy_from_slice(&px);
        }
    }
    (linear, swizzled)
}

/// Precomputed Morton index for every `(ly, pair_x)` in a 16x16 tile (`pair_x in 0..8`):
/// because bit 0 of `lx` maps to bit 0 of the Morton index, `(2*k, ly)` and `(2*k+1, ly)` are
/// ALWAYS adjacent in memory -> 8 contiguous bytes (2 RGBA8 pixels) per copy!
const MORTON_16X16_PAIR_BYTE_LUT: [[u16; 8]; TILE_DIM] = {
    let mut lut = [[0u16; 8]; TILE_DIM];
    let mut y = 0;
    while y < TILE_DIM {
        let mut k = 0;
        while k < 8 {
            lut[y][k] = (morton16(k * 2, y) * TEX_BPP) as u16;
            k += 1;
        }
        y += 1;
    }
    lut
};

/// Hand-optimized Native Morton 16x16 de-swizzle: exploits 2x1 contiguous Morton pairs (8-byte
/// `u64` copies, unrolled 8 pairs per tile row, zero bounds checks via fixed chunks).
fn native_deswizzle_opt_u64pair(swizzled: &[u8], out: &mut [u8]) {
    let (swz_bands, _) = swizzled.as_chunks::<BAND_BYTES>();
    let (out_bands, _) = out.as_chunks_mut::<BAND_BYTES>();
    for (swz_band, out_band) in swz_bands.iter().zip(out_bands) {
        let (tiles, _) = swz_band.as_chunks::<TILE_BYTES>();
        for (tx, tile) in tiles.iter().enumerate() {
            let x_off = tx * (TILE_DIM * TEX_BPP);
            for (ly, row_lut) in MORTON_16X16_PAIR_BYTE_LUT.iter().enumerate() {
                let dst_tile_row = &mut out_band[ly * ROW_BYTES + x_off..ly * ROW_BYTES + x_off + 64];
                let (dst_pairs, _) = dst_tile_row.as_chunks_mut::<8>();
                for k in 0..8 {
                    let s = row_lut[k] as usize;
                    dst_pairs[k].copy_from_slice(&tile[s..s + 8]);
                }
            }
        }
    }
}

/// De-swizzles a full 16-row tile band (`BAND_BYTES` = 64 KiB) from `band_swizzled` into `band_linear`.
fn deswizzle_band_into(band_swizzled: &[u8], band_linear: &mut [u8]) {
    for tx in 0..TILES_X {
        let tile = &band_swizzled[tx * TILE_BYTES..(tx + 1) * TILE_BYTES];
        for ly in 0..TILE_DIM {
            let dst_row = &mut band_linear[ly * ROW_BYTES + tx * TILE_DIM * TEX_BPP..];
            let lut_row = &MORTON_16X16_LUT[ly * TILE_DIM..(ly + 1) * TILE_DIM];
            for (lx, &m) in lut_row.iter().enumerate() {
                let s = (m as usize) * TEX_BPP;
                let d = lx * TEX_BPP;
                dst_row[d..d + 4].copy_from_slice(&tile[s..s + 4]);
            }
        }
    }
}

/// Native in-memory baseline: de-swizzles directly from contiguous slice (0 copies, 0 allocs).
fn native_deswizzle_slice(swizzled: &[u8], out: &mut [u8]) {
    for ty in 0..(TEX_H / TILE_DIM) {
        let band_off = ty * BAND_BYTES;
        deswizzle_band_into(
            &swizzled[band_off..band_off + BAND_BYTES],
            &mut out[band_off..band_off + BAND_BYTES],
        );
    }
}

/// Native streaming baseline: reads one full 64 KiB tile band at a time and de-swizzles into `out`.
fn native_deswizzle_stream(src: &BlobPlan, ctx: &IoCtx, out: &mut [u8]) {
    let mut band_buf = vec![0u8; BAND_BYTES];
    for ty in 0..(TEX_H / TILE_DIM) {
        let band_off = (ty * BAND_BYTES) as u64;
        let n = read_plan_sync(src, ctx, band_off, &mut band_buf).unwrap();
        assert_eq!(n, BAND_BYTES);
        deswizzle_band_into(&band_buf, &mut out[ty * BAND_BYTES..(ty + 1) * BAND_BYTES]);
    }
}

/// 1a. Naive `GatherTransform` emitting per-2x2-sub-quad fragments (16 B each) for exact requested
/// rows — demonstrates what happens without gap coalescing when reading sub-band linear rows!
struct MortonNaiveFragsGather;

impl GatherTransform for MortonNaiveFragsGather {
    fn logical_size(&self) -> u64 {
        TEX_BYTES as u64
    }

    fn max_gather_bytes(&self) -> usize {
        8 * 1024 * 1024
    }

    fn plan_gather(&self, offset: u64, len: usize, out: &mut Vec<GatherRead>) -> VfsResult<()> {
        if len == 0 || offset >= TEX_BYTES as u64 {
            return Ok(());
        }
        let start = offset as usize;
        let end = (start + len).min(TEX_BYTES);
        let y0 = start / ROW_BYTES;
        let y1 = (end - 1) / ROW_BYTES;
        // Emit 4x4 Morton sub-block (64 B = 16 px) spans touching each requested row.
        for y in y0..=y1 {
            let ty = y / TILE_DIM;
            let ly = y % TILE_DIM;
            let sub_y = ly / 4; // 0..4
            let x_start = if y == y0 { (start % ROW_BYTES) / TEX_BPP } else { 0 };
            let x_end = if y == y1 { ((end - 1) % ROW_BYTES) / TEX_BPP } else { TEX_W - 1 };
            let tx0 = x_start / TILE_DIM;
            let tx1 = x_end / TILE_DIM;
            for tx in tx0..=tx1 {
                let tile_base = (ty * TILES_X + tx) * TILE_BYTES;
                for sub_x in 0..4 {
                    // 4x4 sub-tile inside 16x16 Morton tile is a contiguous 64 B block!
                    let sub_morton = morton16(sub_x * 4, sub_y * 4);
                    out.push(GatherRead {
                        upstream_idx: 0,
                        span: ReadSpan {
                            offset: (tile_base + sub_morton * TEX_BPP) as u64,
                            len: 64,
                        },
                    });
                }
            }
        }
        Ok(())
    }

    fn execute(&self, offset: u64, fetched: &[&[u8]], dst: &mut [u8]) -> VfsResult<usize> {
        if dst.is_empty() || offset >= TEX_BYTES as u64 {
            return Ok(0);
        }
        let start = offset as usize;
        let take = dst.len().min(TEX_BYTES - start);
        let end = start + take;
        let y0 = start / ROW_BYTES;
        let y1 = (end - 1) / ROW_BYTES;
        let mut fi = 0usize;
        for y in y0..=y1 {
            let ly = y % TILE_DIM;
            let in_sub_y = ly % 4;
            let x_start = if y == y0 { (start % ROW_BYTES) / TEX_BPP } else { 0 };
            let x_end = if y == y1 { ((end - 1) % ROW_BYTES) / TEX_BPP } else { TEX_W - 1 };
            let tx0 = x_start / TILE_DIM;
            let tx1 = x_end / TILE_DIM;
            for tx in tx0..=tx1 {
                for sub_x in 0..4 {
                    let sub_buf = fetched[fi];
                    fi += 1;
                    for in_sub_x in 0..4 {
                        let gx = tx * TILE_DIM + sub_x * 4 + in_sub_x;
                        let lin_off = (y * TEX_W + gx) * TEX_BPP;
                        if lin_off + 4 <= start || lin_off >= end {
                            continue;
                        }
                        let m_rel = morton16(in_sub_x, in_sub_y) * TEX_BPP;
                        let px = &sub_buf[m_rel..m_rel + 4];
                        let s0 = start.saturating_sub(lin_off);
                        let s1 = (end - lin_off).min(4);
                        dst[lin_off + s0 - start..lin_off + s1 - start]
                            .copy_from_slice(&px[s0..s1]);
                    }
                }
            }
        }
        Ok(take)
    }
}

/// 1a'. Same naive 64 B sub-block `GatherTransform`, but opting into `coalesce_gap_bytes() = 4096`
/// (3 extra lines) to measure gap coalescing rescuing fragmented spans over real OS files.
struct MortonNaiveFragsGap4kGather;

impl GatherTransform for MortonNaiveFragsGap4kGather {
    fn logical_size(&self) -> u64 {
        MortonNaiveFragsGather.logical_size()
    }
    fn max_gather_bytes(&self) -> usize {
        MortonNaiveFragsGather.max_gather_bytes()
    }
    fn coalesce_gap_bytes(&self) -> u64 {
        4096
    }
    fn plan_gather(&self, offset: u64, len: usize, out: &mut Vec<GatherRead>) -> VfsResult<()> {
        MortonNaiveFragsGather.plan_gather(offset, len, out)
    }
    fn execute(&self, offset: u64, fetched: &[&[u8]], dst: &mut [u8]) -> VfsResult<usize> {
        MortonNaiveFragsGather.execute(offset, fetched, dst)
    }
}

/// 1b. Well-written tile-aligned `GatherTransform` (emits whole 1 KiB tiles so `coalesce_gather_reads`
/// automatically collapses a whole tile band into ONE contiguous 64 KiB read).
struct MortonTileAlignedGather;

impl GatherTransform for MortonTileAlignedGather {
    fn logical_size(&self) -> u64 {
        TEX_BYTES as u64
    }

    fn max_gather_bytes(&self) -> usize {
        8 * 1024 * 1024
    }

    fn plan_gather(&self, offset: u64, len: usize, out: &mut Vec<GatherRead>) -> VfsResult<()> {
        if len == 0 || offset >= TEX_BYTES as u64 {
            return Ok(());
        }
        let start = offset as usize;
        let end = (start + len).min(TEX_BYTES);
        let ty0 = (start / ROW_BYTES) / TILE_DIM;
        let ty1 = ((end - 1) / ROW_BYTES) / TILE_DIM;
        for ty in ty0..=ty1 {
            out.push(GatherRead {
                upstream_idx: 0,
                span: ReadSpan {
                    offset: (ty * BAND_BYTES) as u64,
                    len: BAND_BYTES as u64,
                },
            });
        }
        Ok(())
    }

    fn execute(&self, offset: u64, fetched: &[&[u8]], dst: &mut [u8]) -> VfsResult<usize> {
        if dst.is_empty() || offset >= TEX_BYTES as u64 {
            return Ok(0);
        }
        let start = offset as usize;
        let take = dst.len().min(TEX_BYTES - start);
        let end = start + take;
        // Fast path: full aligned 64 KiB tile band(s) use the exact same kernel as native!
        if start.is_multiple_of(BAND_BYTES) && take.is_multiple_of(BAND_BYTES) {
            for (idx, band) in fetched.iter().enumerate() {
                let d0 = idx * BAND_BYTES;
                deswizzle_band_into(band, &mut dst[d0..d0 + BAND_BYTES]);
            }
            return Ok(take);
        }
        let ty0 = (start / ROW_BYTES) / TILE_DIM;
        let y0 = start / ROW_BYTES;
        let y1 = (end - 1) / ROW_BYTES;
        for y in y0..=y1 {
            let ty = y / TILE_DIM;
            let ly = y % TILE_DIM;
            let band = fetched[ty - ty0];
            let lut_row = &MORTON_16X16_LUT[ly * TILE_DIM..(ly + 1) * TILE_DIM];
            let row_start = y * ROW_BYTES;
            let col_byte_start = start.saturating_sub(row_start);
            let col_byte_end = (end - row_start).min(ROW_BYTES);
            if col_byte_start == 0 && col_byte_end == ROW_BYTES {
                let dst_row = &mut dst[row_start - start..row_start - start + ROW_BYTES];
                for tx in 0..TILES_X {
                    let tile = &band[tx * TILE_BYTES..(tx + 1) * TILE_BYTES];
                    let dst_tile = &mut dst_row[tx * TILE_DIM * TEX_BPP..];
                    for (lx, &m) in lut_row.iter().enumerate() {
                        let s = (m as usize) * TEX_BPP;
                        let d = lx * TEX_BPP;
                        dst_tile[d..d + 4].copy_from_slice(&tile[s..s + 4]);
                    }
                }
                continue;
            }
            let px0 = col_byte_start / TEX_BPP;
            let px1 = col_byte_end.div_ceil(TEX_BPP);
            for gx in px0..px1 {
                let tx = gx / TILE_DIM;
                let lx = gx % TILE_DIM;
                let s = tx * TILE_BYTES + (lut_row[lx] as usize) * TEX_BPP;
                let lin_off = row_start + gx * TEX_BPP;
                let b0 = start.saturating_sub(lin_off);
                let b1 = (end - lin_off).min(4);
                dst[lin_off + b0 - start..lin_off + b1 - start]
                    .copy_from_slice(&band[s + b0..s + b1]);
            }
        }
        Ok(take)
    }
}

/// 1c. Custom stateful `SyncBlobLeaf` keeping ONE decoded 64 KiB tile band + 64 KiB scratch buffer
/// (128 KiB fixed RAM total, 0 per-read heap allocations, 1.0x read & decode amplification!).
struct MortonStatefulLeaf {
    upstream: BlobPlan,
    cache: Mutex<MortonBandCache>,
}

struct MortonBandCache {
    band_idx: usize,
    raw_band: Vec<u8>,
    decoded_band: Vec<u8>,
}

impl MortonStatefulLeaf {
    fn new(upstream: BlobPlan) -> Arc<Self> {
        Arc::new(Self {
            upstream,
            cache: Mutex::new(MortonBandCache {
                band_idx: usize::MAX,
                raw_band: vec![0u8; BAND_BYTES],
                decoded_band: vec![0u8; BAND_BYTES],
            }),
        })
    }
}

impl SyncBlobLeaf for MortonStatefulLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
        if dst.is_empty() || offset >= TEX_BYTES as u64 {
            return Ok(0);
        }
        let mut g = self.cache.lock().expect("cache mutex");
        let start = offset as usize;
        let total_take = dst.len().min(TEX_BYTES - start);
        let mut done = 0usize;
        while done < total_take {
            let pos = start + done;
            let band_idx = pos / BAND_BYTES;
            let in_band = pos % BAND_BYTES;
            let step = (total_take - done).min(BAND_BYTES - in_band);
            if g.band_idx != band_idx {
                let raw_off = (band_idx * BAND_BYTES) as u64;
                let n = read_plan_sync(&self.upstream, ctx, raw_off, &mut g.raw_band)?;
                if n < BAND_BYTES {
                    return Err(VfsError::corrupt_archive("truncated morton band"));
                }
                let MortonBandCache {
                    raw_band,
                    decoded_band,
                    ..
                } = &mut *g;
                deswizzle_band_into(raw_band, decoded_band);
                g.band_idx = band_idx;
            }
            dst[done..done + step].copy_from_slice(&g.decoded_band[in_band..in_band + step]);
            done += step;
        }
        Ok(total_take)
    }
}

// ============================================================================
// Workload 2: Planar RGB -> Interleaved RGB24 (3 separate 1 MiB planes -> 3 MiB)
// ============================================================================

const PLANE_PIXELS: usize = 1024 * 1024; // 1 MiB per plane -> 3 MiB RGB24
const RGB24_BYTES: usize = PLANE_PIXELS * 3;

fn build_planar_rgb() -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut r = vec![0u8; PLANE_PIXELS];
    let mut g = vec![0u8; PLANE_PIXELS];
    let mut b = vec![0u8; PLANE_PIXELS];
    let mut expected = vec![0u8; RGB24_BYTES];
    for i in 0..PLANE_PIXELS {
        r[i] = (i & 0xFF) as u8;
        g[i] = ((i >> 3) ^ 0x5A) as u8;
        b[i] = ((i.wrapping_mul(7)) & 0xFF) as u8;
        expected[i * 3] = r[i];
        expected[i * 3 + 1] = g[i];
        expected[i * 3 + 2] = b[i];
    }
    (r, g, b, expected)
}

/// Hand-optimized Native Planar RGB -> RGB24: fixed 16-pixel -> 48-byte chunk loop (zero bounds
/// checks, cleanly auto-vectorized by LLVM).
fn native_planar_rgb_opt_chunked(r: &[u8], g: &[u8], b: &[u8], dst: &mut [u8]) {
    let (rc, _) = r.as_chunks::<16>();
    let (gc, _) = g.as_chunks::<16>();
    let (bc, _) = b.as_chunks::<16>();
    let (dc, _) = dst.as_chunks_mut::<48>();
    for (((r16, g16), b16), d48) in rc.iter().zip(gc).zip(bc).zip(dc) {
        for i in 0..16 {
            d48[i * 3] = r16[i];
            d48[i * 3 + 1] = g16[i];
            d48[i * 3 + 2] = b16[i];
        }
    }
}

fn native_planar_rgb(r: &[u8], g: &[u8], b: &[u8], offset: usize, dst: &mut [u8]) -> usize {
    let take = dst.len().min(RGB24_BYTES.saturating_sub(offset));
    let mut i = 0usize;
    // Handle unaligned head
    while i < take && !(offset + i).is_multiple_of(3) {
        let pos = offset + i;
        let px = pos / 3;
        dst[i] = match pos % 3 {
            0 => r[px],
            1 => g[px],
            _ => b[px],
        };
        i += 1;
    }
    // Tight 3-byte pixel loop
    let mut px = (offset + i) / 3;
    while i + 3 <= take {
        dst[i] = r[px];
        dst[i + 1] = g[px];
        dst[i + 2] = b[px];
        i += 3;
        px += 1;
    }
    // Handle unaligned tail
    while i < take {
        let pos = offset + i;
        let p = pos / 3;
        dst[i] = match pos % 3 {
            0 => r[p],
            1 => g[p],
            _ => b[p],
        };
        i += 1;
    }
    take
}

struct PlanarRgbGather;

impl GatherTransform for PlanarRgbGather {
    fn logical_size(&self) -> u64 {
        RGB24_BYTES as u64
    }

    fn max_gather_bytes(&self) -> usize {
        8 * 1024 * 1024
    }

    fn plan_gather(&self, offset: u64, len: usize, out: &mut Vec<GatherRead>) -> VfsResult<()> {
        if len == 0 || offset >= RGB24_BYTES as u64 {
            return Ok(());
        }
        let start = offset as usize;
        let end = (start + len).min(RGB24_BYTES);
        let px_start = start / 3;
        let px_end = end.div_ceil(3);
        let span = ReadSpan {
            offset: px_start as u64,
            len: (px_end - px_start) as u64,
        };
        for u in 0..3 {
            out.push(GatherRead {
                upstream_idx: u,
                span,
            });
        }
        Ok(())
    }

    fn execute(&self, offset: u64, fetched: &[&[u8]], dst: &mut [u8]) -> VfsResult<usize> {
        let start = offset as usize;
        let take = dst.len().min(RGB24_BYTES.saturating_sub(start));
        let px_start = start / 3;
        let (r, g, b) = (fetched[0], fetched[1], fetched[2]);
        let mut i = 0usize;
        while i < take && !(start + i).is_multiple_of(3) {
            let pos = start + i;
            let rel = pos / 3 - px_start;
            dst[i] = match pos % 3 {
                0 => r[rel],
                1 => g[rel],
                _ => b[rel],
            };
            i += 1;
        }
        let mut rel = (start + i) / 3 - px_start;
        while i + 3 <= take {
            dst[i] = r[rel];
            dst[i + 1] = g[rel];
            dst[i + 2] = b[rel];
            i += 3;
            rel += 1;
        }
        while i < take {
            let pos = start + i;
            let r_i = pos / 3 - px_start;
            dst[i] = match pos % 3 {
                0 => r[r_i],
                1 => g[r_i],
                _ => b[r_i],
            };
            i += 1;
        }
        Ok(take)
    }
}

/// Custom zero-heap-allocation `SyncBlobLeaf` interleaving 3 upstreams via small stack slices.
struct PlanarRgbSyncLeaf {
    planes: [BlobPlan; 3],
}

impl SyncBlobLeaf for PlanarRgbSyncLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
        const CHUNK_PX: usize = 8192; // 3 x 8 KiB on stack = 24 KiB, 0 heap allocs
        let start = offset as usize;
        let total = dst.len().min(RGB24_BYTES.saturating_sub(start));
        let mut r_buf = [0u8; CHUNK_PX];
        let mut g_buf = [0u8; CHUNK_PX];
        let mut b_buf = [0u8; CHUNK_PX];
        let mut done = 0usize;
        while done < total {
            let cur = start + done;
            let px0 = cur / 3;
            let rem_bytes = total - done;
            let max_px = rem_bytes.div_ceil(3).min(CHUNK_PX - 1) + 1;
            let px_cnt = max_px.min(PLANE_PIXELS - px0);
            read_plan_sync(&self.planes[0], ctx, px0 as u64, &mut r_buf[..px_cnt])?;
            read_plan_sync(&self.planes[1], ctx, px0 as u64, &mut g_buf[..px_cnt])?;
            read_plan_sync(&self.planes[2], ctx, px0 as u64, &mut b_buf[..px_cnt])?;
            let max_end_byte = ((px0 + px_cnt) * 3).min(start + total);
            let step = max_end_byte - cur;
            let mut i = 0usize;
            while i < step && !(cur + i).is_multiple_of(3) {
                let pos = cur + i;
                let rel = pos / 3 - px0;
                dst[done + i] = match pos % 3 {
                    0 => r_buf[rel],
                    1 => g_buf[rel],
                    _ => b_buf[rel],
                };
                i += 1;
            }
            let mut rel = (cur + i) / 3 - px0;
            while i + 3 <= step {
                dst[done + i] = r_buf[rel];
                dst[done + i + 1] = g_buf[rel];
                dst[done + i + 2] = b_buf[rel];
                i += 3;
                rel += 1;
            }
            while i < step {
                let pos = cur + i;
                let r_i = pos / 3 - px0;
                dst[done + i] = match pos % 3 {
                    0 => r_buf[r_i],
                    1 => g_buf[r_i],
                    _ => b_buf[r_i],
                };
                i += 1;
            }
            done += step;
        }
        Ok(total)
    }
}

/// Simulated remote async leaf (e.g. WebDAV / S3) with fixed per-request RTT latency.
struct DelayedAsyncLeaf {
    data: Arc<[u8]>,
    delay: Duration,
    reads: AtomicU64,
}

impl DelayedAsyncLeaf {
    fn new(data: Vec<u8>, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            data: Arc::from(data),
            delay,
            reads: AtomicU64::new(0),
        })
    }
}

impl AsyncBlobLeaf for DelayedAsyncLeaf {
    fn read_at(&self, _ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>> {
        let data = Arc::clone(&self.data);
        let delay = self.delay;
        self.reads.fetch_add(1, Ordering::Relaxed);
        MaybeAsync::pending(async move {
            tokio::time::sleep(delay).await;
            let start = (offset as usize).min(data.len());
            let end = start.saturating_add(len).min(data.len());
            Ok(data[start..end].to_vec())
        })
    }
}

/// Concurrent 3-way `AsyncBlobLeaf` for Planar RGB (issues all 3 upstream reads in parallel!).
struct PlanarRgbConcurrentAsyncLeaf {
    planes: [BlobPlan; 3],
}

impl AsyncBlobLeaf for PlanarRgbConcurrentAsyncLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>> {
        let start = offset as usize;
        let take = len.min(RGB24_BYTES.saturating_sub(start));
        if take == 0 {
            return MaybeAsync::ready(Ok(Vec::new()));
        }
        let px0 = start / 3;
        let px_len = (start + take).div_ceil(3) - px0;
        let p0 = self.planes[0].clone();
        let p1 = self.planes[1].clone();
        let p2 = self.planes[2].clone();
        let ctx = ctx.clone();
        MaybeAsync::pending(async move {
            let (r, g, b) = tokio::try_join!(
                BlobExecutor::read_owned(&p0, &ctx, px0 as u64, px_len),
                BlobExecutor::read_owned(&p1, &ctx, px0 as u64, px_len),
                BlobExecutor::read_owned(&p2, &ctx, px0 as u64, px_len),
            )?;
            let mut out = vec![0u8; take];
            let mut i = 0usize;
            while i < take && !(start + i).is_multiple_of(3) {
                let pos = start + i;
                let rel = pos / 3 - px0;
                out[i] = match pos % 3 {
                    0 => r[rel],
                    1 => g[rel],
                    _ => b[rel],
                };
                i += 1;
            }
            let mut rel = (start + i) / 3 - px0;
            while i + 3 <= take {
                out[i] = r[rel];
                out[i + 1] = g[rel];
                out[i + 2] = b[rel];
                i += 3;
                rel += 1;
            }
            while i < take {
                let pos = start + i;
                let r_i = pos / 3 - px0;
                out[i] = match pos % 3 {
                    0 => r[r_i],
                    1 => g[r_i],
                    _ => b[r_i],
                };
                i += 1;
            }
            Ok(out)
        })
    }
}

// ============================================================================
// Workload 3: Seekable Chunked Zlib Container (64 x 64 KiB independent frames)
// ============================================================================

const CHUNK_LOGICAL: usize = 64 * 1024;
const CHUNK_COUNT: usize = 64;
const CHUNKED_TOTAL: usize = CHUNK_LOGICAL * CHUNK_COUNT; // 4 MiB

struct ChunkIndex {
    spans: Vec<ReadSpan>,
}

fn build_chunked_zlib() -> (Vec<u8>, Vec<u8>, Arc<ChunkIndex>) {
    // Realistic compressible structured payload (~3:1 ratio, mixed ASCII + binary counters).
    let mut plain = vec![0u8; CHUNKED_TOTAL];
    for (i, b) in plain.iter_mut().enumerate() {
        let blk = i / 64;
        let off = i % 64;
        *b = if off < 48 {
            b"ASSET_RECORD_HEADER_PAYLOAD_V01_METADATA_STRUCT_"[off]
        } else {
            ((blk.wrapping_mul(31) + off) & 0xFF) as u8
        };
    }

    let mut compressed = Vec::new();
    let mut spans = Vec::with_capacity(CHUNK_COUNT);
    for c in 0..CHUNK_COUNT {
        let start_off = compressed.len() as u64;
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        std::io::Write::write_all(&mut enc, &plain[c * CHUNK_LOGICAL..(c + 1) * CHUNK_LOGICAL])
            .unwrap();
        let frame = enc.finish().unwrap();
        let flen = frame.len() as u64;
        compressed.extend_from_slice(&frame);
        spans.push(ReadSpan {
            offset: start_off,
            len: flen,
        });
    }
    (plain, compressed, Arc::new(ChunkIndex { spans }))
}

fn decode_zlib_frame_into(compressed: &[u8], dst: &mut [u8]) -> VfsResult<()> {
    let mut dec = ZlibDecoder::new(compressed);
    dec.read_exact(dst)
        .map_err(|e| VfsError::corrupt_archive(format!("zlib frame decode: {e}")))
}

fn native_decode_chunked_zlib(compressed: &[u8], index: &ChunkIndex, out: &mut [u8]) {
    for (c, sp) in index.spans.iter().enumerate() {
        let s = sp.offset as usize;
        let e = s + sp.len as usize;
        decode_zlib_frame_into(&compressed[s..e], &mut out[c * CHUNK_LOGICAL..(c + 1) * CHUNK_LOGICAL])
            .unwrap();
    }
}

struct ChunkedZlibGather {
    index: Arc<ChunkIndex>,
}

impl GatherTransform for ChunkedZlibGather {
    fn logical_size(&self) -> u64 {
        CHUNKED_TOTAL as u64
    }

    fn max_gather_bytes(&self) -> usize {
        8 * 1024 * 1024
    }

    fn plan_gather(&self, offset: u64, len: usize, out: &mut Vec<GatherRead>) -> VfsResult<()> {
        if len == 0 || offset >= CHUNKED_TOTAL as u64 {
            return Ok(());
        }
        let start = offset as usize;
        let end = (start + len).min(CHUNKED_TOTAL);
        let c0 = start / CHUNK_LOGICAL;
        let c1 = (end - 1) / CHUNK_LOGICAL;
        for c in c0..=c1 {
            out.push(GatherRead {
                upstream_idx: 0,
                span: self.index.spans[c],
            });
        }
        Ok(())
    }

    fn execute(&self, offset: u64, fetched: &[&[u8]], dst: &mut [u8]) -> VfsResult<usize> {
        if dst.is_empty() || offset >= CHUNKED_TOTAL as u64 {
            return Ok(0);
        }
        let start = offset as usize;
        let take = dst.len().min(CHUNKED_TOTAL - start);
        let end = start + take;
        let c0 = start / CHUNK_LOGICAL;
        let c1 = (end - 1) / CHUNK_LOGICAL;
        let mut frame_buf: Option<Vec<u8>> = None;
        let mut written = 0usize;
        for c in c0..=c1 {
            let f_start = c * CHUNK_LOGICAL;
            let slice_start = start.saturating_sub(f_start);
            let slice_end = (end - f_start).min(CHUNK_LOGICAL);
            let step = slice_end - slice_start;
            if slice_start == 0 && step == CHUNK_LOGICAL {
                // Fast path: full aligned frame writes straight into `dst` (no scratch buffer).
                decode_zlib_frame_into(fetched[c - c0], &mut dst[written..written + CHUNK_LOGICAL])?;
            } else {
                let buf = frame_buf.get_or_insert_with(|| vec![0u8; CHUNK_LOGICAL]);
                decode_zlib_frame_into(fetched[c - c0], buf)?;
                dst[written..written + step].copy_from_slice(&buf[slice_start..slice_end]);
            }
            written += step;
        }
        Ok(written)
    }
}

struct ChunkedZlibStatefulLeaf {
    upstream: BlobPlan,
    index: Arc<ChunkIndex>,
    cache: Mutex<(usize, Vec<u8>, Vec<u8>)>, // (frame_idx, comp_scratch, plain_frame)
}

impl ChunkedZlibStatefulLeaf {
    fn new(upstream: BlobPlan, index: Arc<ChunkIndex>) -> Arc<Self> {
        Arc::new(Self {
            upstream,
            index,
            cache: Mutex::new((usize::MAX, Vec::with_capacity(CHUNK_LOGICAL), vec![0u8; CHUNK_LOGICAL])),
        })
    }
}

impl SyncBlobLeaf for ChunkedZlibStatefulLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
        if dst.is_empty() || offset >= CHUNKED_TOTAL as u64 {
            return Ok(0);
        }
        let mut g = self.cache.lock().expect("cache mutex");
        let start = offset as usize;
        let total = dst.len().min(CHUNKED_TOTAL - start);
        let mut done = 0usize;
        while done < total {
            let pos = start + done;
            let c = pos / CHUNK_LOGICAL;
            let in_c = pos % CHUNK_LOGICAL;
            let step = (total - done).min(CHUNK_LOGICAL - in_c);
            if g.0 != c {
                let sp = self.index.spans[c];
                g.1.resize(sp.len as usize, 0);
                let n = read_plan_sync(&self.upstream, ctx, sp.offset, &mut g.1)?;
                if n < sp.len as usize {
                    return Err(VfsError::corrupt_archive("truncated compressed chunk"));
                }
                let (_, comp, plain) = &mut *g;
                decode_zlib_frame_into(comp, plain)?;
                g.0 = c;
            }
            dst[done..done + step].copy_from_slice(&g.2[in_c..in_c + step]);
            done += step;
        }
        Ok(total)
    }
}

// ============================================================================
// Diagnostic Accounting + Correctness Proof + Criterion Benchmarks
// ============================================================================

struct BenchFixtures {
    temp_dir: PathBuf,
    morton_expected: Vec<u8>,
    morton_swizzled: Arc<[u8]>,
    morton_mem_src: Arc<CountingLeaf>,
    morton_disk_src: Arc<CountingLeaf>,
    r_plane: Vec<u8>,
    g_plane: Vec<u8>,
    b_plane: Vec<u8>,
    rgb_expected: Vec<u8>,
    rgb_plane_counters: [Arc<CountingLeaf>; 3],
    zlib_expected: Vec<u8>,
    zlib_comp: Arc<[u8]>,
    zlib_src: Arc<CountingLeaf>,
    zlib_index: Arc<ChunkIndex>,
}

impl BenchFixtures {
    fn new() -> Self {
        let base = if cfg!(windows) {
            std::env::temp_dir()
        } else {
            std::env::temp_dir()
        };
        let temp_dir = base.join(format!("anymount_gather_eval_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).expect("create temp bench dir");

        let (morton_expected, morton_swizzled) = build_morton_texture();
        let disk_path = temp_dir.join("morton_4m.bin");
        fs::write(&disk_path, &morton_swizzled).expect("write morton disk file");

        let local = LocalSource::bind(
            LocalConfig {
                root: temp_dir.clone(),
                scope_tag: 1,
                writable: false,
                block_symlinks: false,
            },
            SinkExecModel::SyncThreadPool,
            #[cfg(windows)]
            None,
        )
        .expect("bind local source");
        let ctx = IoCtx::default();
        let (_, disk_plan) = futures_lite::future::block_on(
            local.open_read(&ctx, anymount_core::VfsPath::parse_posix("/morton_4m.bin").unwrap().as_ref()),
        )
        .expect("open disk morton file");
        // Warm OS Page Cache once.
        let mut warm = vec![0u8; TEX_BYTES];
        read_plan_sync(&disk_plan, &ctx, 0, &mut warm).unwrap();
        black_box(&warm);

        let morton_swizzled: Arc<[u8]> = Arc::from(morton_swizzled);
        let morton_mem_src = CountingLeaf::new(BlobPlan::from_memory(Arc::clone(&morton_swizzled)));
        let morton_disk_src = CountingLeaf::new(disk_plan);

        let (r_plane, g_plane, b_plane, rgb_expected) = build_planar_rgb();
        let rgb_plane_counters = [
            CountingLeaf::new(BlobPlan::from_memory(Arc::from(r_plane.clone()))),
            CountingLeaf::new(BlobPlan::from_memory(Arc::from(g_plane.clone()))),
            CountingLeaf::new(BlobPlan::from_memory(Arc::from(b_plane.clone()))),
        ];

        let (zlib_expected, zlib_comp, zlib_index) = build_chunked_zlib();
        let zlib_comp: Arc<[u8]> = Arc::from(zlib_comp);
        let zlib_src = CountingLeaf::new(BlobPlan::from_memory(Arc::clone(&zlib_comp)));

        Self {
            temp_dir,
            morton_expected,
            morton_swizzled,
            morton_mem_src,
            morton_disk_src,
            r_plane,
            g_plane,
            b_plane,
            rgb_expected,
            rgb_plane_counters,
            zlib_expected,
            zlib_comp,
            zlib_src,
            zlib_index,
        }
    }
}

impl Drop for BenchFixtures {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

fn run_diagnostics_and_verify(fx: &BenchFixtures) {
    let ctx = IoCtx::default();
    let salt = AtomicUsize::new(100);
    let next_salt = || salt.fetch_add(1, Ordering::Relaxed) as u64;

    println!("\n==================== REAL-WORLD GATHER TRANSFORM DIAGNOSTICS ====================");
    println!(
        "{:<48} | {:>7} | {:>7} | {:>8} | {:>9} | {:>8}",
        "Scenario / Variant", "UpReads", "ReadAmp", "Allocs", "AllocMiB", "PeakKiB"
    );
    println!("{}", "-".repeat(102));

    let report = |label: &str,
                      expected: &[u8],
                      logical_bytes: usize,
                      counters: &[&Arc<CountingLeaf>],
                      work: &mut dyn FnMut(&mut [u8])| {
        let mut out = vec![0u8; expected.len()];
        for c in counters {
            c.reset();
        }
        let (_, st) = measure_allocs(|| work(&mut out));
        assert_eq!(out.as_slice(), expected, "MISMATCH in {label}");
        let (reads, bytes) = counters.iter().fold((0u64, 0u64), |(r, b), c| {
            let (cr, cb) = c.snapshot();
            (r + cr, b + cb)
        });
        let amp = bytes as f64 / logical_bytes as f64;
        println!(
            "{:<48} | {:>7} | {:>6.2}x | {:>8} | {:>9.2} | {:>8.1}",
            label,
            reads,
            amp,
            st.calls,
            st.bytes as f64 / (1024.0 * 1024.0),
            st.peak_live as f64 / 1024.0
        );
    };

    // --- 1. Morton 16x16 De-Swizzle (4 MiB) ---
    let mem_src_plan = fx.morton_mem_src.into_plan(TEX_BYTES as u64);
    let naive_plan = BlobPlan::from_transform(
        Arc::from([Arc::new(mem_src_plan.clone())]),
        Arc::new(MortonNaiveFragsGather),
    );
    let naive_gap_plan = BlobPlan::from_transform(
        Arc::from([Arc::new(mem_src_plan.clone())]),
        Arc::new(MortonNaiveFragsGap4kGather),
    );
    let aligned_plan = BlobPlan::from_transform(
        Arc::from([Arc::new(mem_src_plan.clone())]),
        Arc::new(MortonTileAlignedGather),
    );
    let stateful_plan = BlobPlan::from_sync_leaf(
        MortonStatefulLeaf::new(mem_src_plan.clone()),
        LogicalRange::exact(0, TEX_BYTES as u64),
    );

    report("1a. Morton 4MiB Native-Opt (u64 pair)", &fx.morton_expected, TEX_BYTES, &[], &mut |out| {
        native_deswizzle_opt_u64pair(&fx.morton_swizzled, out);
    });
    report("1a. Morton 4MiB Native (slice, 0-copy)", &fx.morton_expected, TEX_BYTES, &[], &mut |out| {
        native_deswizzle_slice(&fx.morton_swizzled, out);
    });
    report("1a'. Morton 4MiB Native (64KiB stream)", &fx.morton_expected, TEX_BYTES, &[&fx.morton_mem_src], &mut |out| {
        native_deswizzle_stream(&mem_src_plan, &ctx, out);
    });
    for &(label_sz, sz) in &[("64KiB", 64 * 1024), ("16KiB", 16 * 1024), ("4KiB", 4 * 1024)] {
        report(
            &format!("1b. Morton Gather-NaiveFrags ({label_sz} read)"),
            &fx.morton_expected,
            TEX_BYTES,
            &[&fx.morton_mem_src],
            &mut |out| scan_plan_chunks(&naive_plan, TEX_BYTES, sz, &ctx, out),
        );
        report(
            &format!("1b'. Morton Gather-NaiveGap4K ({label_sz} read)"),
            &fx.morton_expected,
            TEX_BYTES,
            &[&fx.morton_mem_src],
            &mut |out| scan_plan_chunks(&naive_gap_plan, TEX_BYTES, sz, &ctx, out),
        );
        report(
            &format!("1c. Morton Gather-TileAligned ({label_sz} read)"),
            &fx.morton_expected,
            TEX_BYTES,
            &[&fx.morton_mem_src],
            &mut |out| scan_plan_chunks(&aligned_plan, TEX_BYTES, sz, &ctx, out),
        );
        let cached = wrap_block_cache(aligned_plan.clone(), TEX_BYTES as u64, 64 * 1024, 2 * 1024 * 1024, next_salt());
        report(
            &format!("1d. Morton Gather+BlockCache64K ({label_sz} read)"),
            &fx.morton_expected,
            TEX_BYTES,
            &[&fx.morton_mem_src],
            &mut |out| scan_plan_chunks(&cached, TEX_BYTES, sz, &ctx, out),
        );
        report(
            &format!("1e. Morton StatefulLeaf-1Band ({label_sz} read)"),
            &fx.morton_expected,
            TEX_BYTES,
            &[&fx.morton_mem_src],
            &mut |out| scan_plan_chunks(&stateful_plan, TEX_BYTES, sz, &ctx, out),
        );
    }

    // --- 2. Planar RGB -> RGB24 (3 MiB) ---
    let plane_plans: [BlobPlan; 3] = std::array::from_fn(|i| {
        fx.rgb_plane_counters[i].into_plan(PLANE_PIXELS as u64)
    });
    let plane_refs: [&Arc<CountingLeaf>; 3] = [
        &fx.rgb_plane_counters[0],
        &fx.rgb_plane_counters[1],
        &fx.rgb_plane_counters[2],
    ];
    let rgb_gather = BlobPlan::from_transform(
        Arc::from([
            Arc::new(plane_plans[0].clone()),
            Arc::new(plane_plans[1].clone()),
            Arc::new(plane_plans[2].clone()),
        ]),
        Arc::new(PlanarRgbGather),
    );
    let rgb_sync_leaf = BlobPlan::from_sync_leaf(
        Arc::new(PlanarRgbSyncLeaf {
            planes: plane_plans.clone(),
        }),
        LogicalRange::exact(0, RGB24_BYTES as u64),
    );

    report("2a. PlanarRGB 3MiB Native-Opt (16px chunk)", &fx.rgb_expected, RGB24_BYTES, &[], &mut |out| {
        native_planar_rgb_opt_chunked(&fx.r_plane, &fx.g_plane, &fx.b_plane, out);
    });
    report("2a'. PlanarRGB 3MiB Native (scalar 64KiB)", &fx.rgb_expected, RGB24_BYTES, &[], &mut |out| {
        let mut off = 0;
        while off < RGB24_BYTES {
            let take = (RGB24_BYTES - off).min(64 * 1024);
            native_planar_rgb(&fx.r_plane, &fx.g_plane, &fx.b_plane, off, &mut out[off..off + take]);
            off += take;
        }
    });
    for &(label_sz, sz) in &[("64KiB", 64 * 1024), ("4KiB", 4 * 1024)] {
        report(
            &format!("2b. PlanarRGB GatherTransform ({label_sz} read)"),
            &fx.rgb_expected,
            RGB24_BYTES,
            &plane_refs,
            &mut |out| scan_plan_chunks(&rgb_gather, RGB24_BYTES, sz, &ctx, out),
        );
        report(
            &format!("2c. PlanarRGB SyncBlobLeaf ({label_sz} read)"),
            &fx.rgb_expected,
            RGB24_BYTES,
            &plane_refs,
            &mut |out| scan_plan_chunks(&rgb_sync_leaf, RGB24_BYTES, sz, &ctx, out),
        );
    }

    // --- 3. Seekable Chunked Zlib (64 x 64 KiB = 4 MiB) ---
    let z_comp_len = fx.zlib_comp.len();
    let z_src_plan = fx.zlib_src.into_plan(z_comp_len as u64);
    let z_gather = BlobPlan::from_transform(
        Arc::from([Arc::new(z_src_plan.clone())]),
        Arc::new(ChunkedZlibGather {
            index: Arc::clone(&fx.zlib_index),
        }),
    );
    let z_stateful = BlobPlan::from_sync_leaf(
        ChunkedZlibStatefulLeaf::new(z_src_plan.clone(), Arc::clone(&fx.zlib_index)),
        LogicalRange::exact(0, CHUNKED_TOTAL as u64),
    );
    report(
        &format!("3.0 ChunkedZlib Native (slice, {}KiB comp)", z_comp_len / 1024),
        &fx.zlib_expected,
        z_comp_len,
        &[],
        &mut |out| native_decode_chunked_zlib(&fx.zlib_comp, &fx.zlib_index, out),
    );
    for &(label_sz, sz) in &[("64KiB", 64 * 1024), ("4KiB", 4 * 1024)] {
        report(
            &format!("3a. ChunkedZlib Gather ({label_sz} read)"),
            &fx.zlib_expected,
            z_comp_len,
            &[&fx.zlib_src],
            &mut |out| scan_plan_chunks(&z_gather, CHUNKED_TOTAL, sz, &ctx, out),
        );
        let z_cached = wrap_block_cache(z_gather.clone(), CHUNKED_TOTAL as u64, 64 * 1024, 2 * 1024 * 1024, next_salt());
        report(
            &format!("3b. ChunkedZlib Gather+BlockCache64K ({label_sz})"),
            &fx.zlib_expected,
            z_comp_len,
            &[&fx.zlib_src],
            &mut |out| scan_plan_chunks(&z_cached, CHUNKED_TOTAL, sz, &ctx, out),
        );
        report(
            &format!("3c. ChunkedZlib StatefulLeaf ({label_sz} read)"),
            &fx.zlib_expected,
            z_comp_len,
            &[&fx.zlib_src],
            &mut |out| scan_plan_chunks(&z_stateful, CHUNKED_TOTAL, sz, &ctx, out),
        );
    }

    // --- 4. Simulated Remote Async 3-plane RTT (2 ms per upstream read, 5 x 64 KiB reads) ---
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let delay = Duration::from_millis(2);
    let a0 = BlobPlan::from_async_leaf(
        DelayedAsyncLeaf::new(fx.r_plane.clone(), delay),
        LogicalRange::exact(0, PLANE_PIXELS as u64),
    );
    let a1 = BlobPlan::from_async_leaf(
        DelayedAsyncLeaf::new(fx.g_plane.clone(), delay),
        LogicalRange::exact(0, PLANE_PIXELS as u64),
    );
    let a2 = BlobPlan::from_async_leaf(
        DelayedAsyncLeaf::new(fx.b_plane.clone(), delay),
        LogicalRange::exact(0, PLANE_PIXELS as u64),
    );
    let async_gather = BlobPlan::from_transform(
        Arc::from([Arc::new(a0.clone()), Arc::new(a1.clone()), Arc::new(a2.clone())]),
        Arc::new(PlanarRgbGather),
    );
    let async_concurrent = BlobPlan::from_async_leaf(
        Arc::new(PlanarRgbConcurrentAsyncLeaf { planes: [a0, a1, a2] }),
        LogicalRange::exact(0, RGB24_BYTES as u64),
    );
    let (serial_ms, conc_ms) = rt.block_on(async {
        let t0 = Instant::now();
        for i in 0..5 {
            let got = BlobExecutor::read_owned(&async_gather, &ctx, (i * 64 * 1024) as u64, 64 * 1024)
                .await
                .unwrap();
            assert_eq!(&got, &fx.rgb_expected[i * 64 * 1024..(i + 1) * 64 * 1024]);
        }
        let d_serial = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        for i in 0..5 {
            let got = BlobExecutor::read_owned(&async_concurrent, &ctx, (i * 64 * 1024) as u64, 64 * 1024)
                .await
                .unwrap();
            assert_eq!(&got, &fx.rgb_expected[i * 64 * 1024..(i + 1) * 64 * 1024]);
        }
        let d_conc = t1.elapsed().as_secs_f64() * 1000.0;
        (d_serial, d_conc)
    });
    println!("{}", "-".repeat(102));
    println!(
        "4. Async Remote 3-Plane RGB (5 x 64KiB, 2ms RTT): GatherTransform(concurrent) = {serial_ms:.1} ms | Concurrent AsyncBlobLeaf = {conc_ms:.1} ms ({:.2}x ratio)",
        serial_ms / conc_ms
    );
    println!("=================================================================================\n");
}

fn bench_workloads(c: &mut Criterion, fx: &BenchFixtures) {
    let ctx = IoCtx::default();
    let mut out_4m = vec![0u8; TEX_BYTES];
    let mut out_3m = vec![0u8; RGB24_BYTES];

    // ---- Group 1: Morton 16x16 De-Swizzle (In-Memory Upstream) ----
    {
        let mut g = c.benchmark_group("1_morton_16x16_mem_4MiB");
        g.throughput(Throughput::Bytes(TEX_BYTES as u64));
        g.sample_size(20);
        g.measurement_time(Duration::from_secs(3));

        let mem_plan = fx.morton_mem_src.inner.clone();
        let naive = BlobPlan::from_transform(Arc::from([Arc::new(mem_plan.clone())]), Arc::new(MortonNaiveFragsGather));
        let aligned = BlobPlan::from_transform(Arc::from([Arc::new(mem_plan.clone())]), Arc::new(MortonTileAlignedGather));
        let stateful = BlobPlan::from_sync_leaf(
            MortonStatefulLeaf::new(mem_plan.clone()),
            LogicalRange::exact(0, TEX_BYTES as u64),
        );

        g.bench_function("native_opt_u64pair", |b| {
            b.iter(|| {
                native_deswizzle_opt_u64pair(&fx.morton_swizzled, &mut out_4m);
                black_box(&out_4m[0]);
            })
        });
        g.bench_function("native_slice_0copy", |b| {
            b.iter(|| {
                native_deswizzle_slice(&fx.morton_swizzled, &mut out_4m);
                black_box(&out_4m[0]);
            })
        });
        g.bench_function("native_stream_band64k", |b| {
            b.iter(|| {
                native_deswizzle_stream(&mem_plan, &ctx, &mut out_4m);
                black_box(&out_4m[0]);
            })
        });

        for &(label, sz) in &[("64KiB", 64 * 1024), ("4KiB", 4 * 1024)] {
            g.bench_with_input(BenchmarkId::new("gather_naive_frags", label), &sz, |b, &sz| {
                b.iter(|| {
                    scan_plan_chunks(&naive, TEX_BYTES, sz, &ctx, &mut out_4m);
                    black_box(&out_4m[0]);
                })
            });
            g.bench_with_input(BenchmarkId::new("gather_tile_aligned", label), &sz, |b, &sz| {
                b.iter(|| {
                    scan_plan_chunks(&aligned, TEX_BYTES, sz, &ctx, &mut out_4m);
                    black_box(&out_4m[0]);
                })
            });
            g.bench_with_input(BenchmarkId::new("gather_plus_block_cache64k_cold", label), &sz, |b, &sz| {
                b.iter_batched(
                    || wrap_block_cache(aligned.clone(), TEX_BYTES as u64, 64 * 1024, 256 * 1024, 999),
                    |cached| {
                        scan_plan_chunks(&cached, TEX_BYTES, sz, &ctx, &mut out_4m);
                        black_box(&out_4m[0]);
                    },
                    BatchSize::SmallInput,
                )
            });
            g.bench_with_input(BenchmarkId::new("stateful_leaf_1band", label), &sz, |b, &sz| {
                b.iter(|| {
                    scan_plan_chunks(&stateful, TEX_BYTES, sz, &ctx, &mut out_4m);
                    black_box(&out_4m[0]);
                })
            });
        }
        g.finish();
    }

    // ---- Group 2: Morton 16x16 De-Swizzle (Real OS Page Cache LocalSource File!) ----
    {
        let mut g = c.benchmark_group("2_morton_16x16_localfile_4MiB");
        g.throughput(Throughput::Bytes(TEX_BYTES as u64));
        g.sample_size(15);
        g.measurement_time(Duration::from_secs(3));

        let disk_plan = fx.morton_disk_src.inner.clone();
        let naive = BlobPlan::from_transform(Arc::from([Arc::new(disk_plan.clone())]), Arc::new(MortonNaiveFragsGather));
        let naive_gap4k = BlobPlan::from_transform(Arc::from([Arc::new(disk_plan.clone())]), Arc::new(MortonNaiveFragsGap4kGather));
        let aligned = BlobPlan::from_transform(Arc::from([Arc::new(disk_plan.clone())]), Arc::new(MortonTileAlignedGather));
        let stateful = BlobPlan::from_sync_leaf(
            MortonStatefulLeaf::new(disk_plan.clone()),
            LogicalRange::exact(0, TEX_BYTES as u64),
        );

        g.bench_function("native_stream_band64k", |b| {
            b.iter(|| {
                native_deswizzle_stream(&disk_plan, &ctx, &mut out_4m);
                black_box(&out_4m[0]);
            })
        });
        g.bench_function("gather_naive_frags_4KiB", |b| {
            b.iter(|| {
                scan_plan_chunks(&naive, TEX_BYTES, 4 * 1024, &ctx, &mut out_4m);
                black_box(&out_4m[0]);
            })
        });
        g.bench_function("gather_naive_frags_gap4k_4KiB", |b| {
            b.iter(|| {
                scan_plan_chunks(&naive_gap4k, TEX_BYTES, 4 * 1024, &ctx, &mut out_4m);
                black_box(&out_4m[0]);
            })
        });
        g.bench_function("gather_tile_aligned_64KiB", |b| {
            b.iter(|| {
                scan_plan_chunks(&aligned, TEX_BYTES, 64 * 1024, &ctx, &mut out_4m);
                black_box(&out_4m[0]);
            })
        });
        g.bench_function("gather_tile_aligned_4KiB", |b| {
            b.iter(|| {
                scan_plan_chunks(&aligned, TEX_BYTES, 4 * 1024, &ctx, &mut out_4m);
                black_box(&out_4m[0]);
            })
        });
        g.bench_function("gather_plus_block_cache64k_4KiB_cold", |b| {
            b.iter_batched(
                || wrap_block_cache(aligned.clone(), TEX_BYTES as u64, 64 * 1024, 256 * 1024, 998),
                |cached| {
                    scan_plan_chunks(&cached, TEX_BYTES, 4 * 1024, &ctx, &mut out_4m);
                    black_box(&out_4m[0]);
                },
                BatchSize::SmallInput,
            )
        });
        g.bench_function("stateful_leaf_1band_4KiB", |b| {
            b.iter(|| {
                scan_plan_chunks(&stateful, TEX_BYTES, 4 * 1024, &ctx, &mut out_4m);
                black_box(&out_4m[0]);
            })
        });
        g.finish();
    }

    // ---- Group 3: Planar RGB -> Interleaved RGB24 (3 MiB, 64 KiB read) ----
    {
        let mut g = c.benchmark_group("3_planar_rgb24_sync_3MiB");
        g.throughput(Throughput::Bytes(RGB24_BYTES as u64));
        g.sample_size(25);
        g.measurement_time(Duration::from_secs(3));

        let planes = [
            fx.rgb_plane_counters[0].inner.clone(),
            fx.rgb_plane_counters[1].inner.clone(),
            fx.rgb_plane_counters[2].inner.clone(),
        ];
        let rgb_gather = BlobPlan::from_transform(
            Arc::from([
                Arc::new(planes[0].clone()),
                Arc::new(planes[1].clone()),
                Arc::new(planes[2].clone()),
            ]),
            Arc::new(PlanarRgbGather),
        );
        let rgb_sync_leaf = BlobPlan::from_sync_leaf(
            Arc::new(PlanarRgbSyncLeaf { planes }),
            LogicalRange::exact(0, RGB24_BYTES as u64),
        );

        g.bench_function("native_opt_16px_chunk", |b| {
            b.iter(|| {
                native_planar_rgb_opt_chunked(&fx.r_plane, &fx.g_plane, &fx.b_plane, &mut out_3m);
                black_box(&out_3m[0]);
            })
        });
        g.bench_function("native_direct", |b| {
            b.iter(|| {
                let mut off = 0;
                while off < RGB24_BYTES {
                    let take = (RGB24_BYTES - off).min(64 * 1024);
                    native_planar_rgb(&fx.r_plane, &fx.g_plane, &fx.b_plane, off, &mut out_3m[off..off + take]);
                    off += take;
                }
                black_box(&out_3m[0]);
            })
        });
        for &(label, sz) in &[("64KiB", 64 * 1024), ("4KiB", 4 * 1024)] {
            g.bench_with_input(BenchmarkId::new("gather_transform", label), &sz, |b, &sz| {
                b.iter(|| {
                    scan_plan_chunks(&rgb_gather, RGB24_BYTES, sz, &ctx, &mut out_3m);
                    black_box(&out_3m[0]);
                })
            });
            g.bench_with_input(BenchmarkId::new("sync_blob_leaf", label), &sz, |b, &sz| {
                b.iter(|| {
                    scan_plan_chunks(&rgb_sync_leaf, RGB24_BYTES, sz, &ctx, &mut out_3m);
                    black_box(&out_3m[0]);
                })
            });
        }
        g.finish();
    }

    // ---- Group 4: Seekable Chunked Zlib (64 x 64 KiB = 4 MiB) ----
    {
        let mut g = c.benchmark_group("4_chunked_zlib_4MiB");
        g.throughput(Throughput::Bytes(CHUNKED_TOTAL as u64));
        g.sample_size(15);
        g.measurement_time(Duration::from_secs(3));

        let z_src = fx.zlib_src.inner.clone();
        let z_gather = BlobPlan::from_transform(
            Arc::from([Arc::new(z_src.clone())]),
            Arc::new(ChunkedZlibGather {
                index: Arc::clone(&fx.zlib_index),
            }),
        );
        let z_stateful = BlobPlan::from_sync_leaf(
            ChunkedZlibStatefulLeaf::new(z_src.clone(), Arc::clone(&fx.zlib_index)),
            LogicalRange::exact(0, CHUNKED_TOTAL as u64),
        );

        g.bench_function("native_slice_direct", |b| {
            b.iter(|| {
                native_decode_chunked_zlib(&fx.zlib_comp, &fx.zlib_index, &mut out_4m);
                black_box(&out_4m[0]);
            })
        });

        for &(label, sz) in &[("64KiB", 64 * 1024), ("4KiB", 4 * 1024)] {
            g.bench_with_input(BenchmarkId::new("gather_bare", label), &sz, |b, &sz| {
                b.iter(|| {
                    scan_plan_chunks(&z_gather, CHUNKED_TOTAL, sz, &ctx, &mut out_4m);
                    black_box(&out_4m[0]);
                })
            });
            g.bench_with_input(BenchmarkId::new("gather_plus_block_cache64k_cold", label), &sz, |b, &sz| {
                b.iter_batched(
                    || wrap_block_cache(z_gather.clone(), CHUNKED_TOTAL as u64, 64 * 1024, 256 * 1024, 997),
                    |cached| {
                        scan_plan_chunks(&cached, CHUNKED_TOTAL, sz, &ctx, &mut out_4m);
                        black_box(&out_4m[0]);
                    },
                    BatchSize::SmallInput,
                )
            });
            g.bench_with_input(BenchmarkId::new("stateful_leaf_1frame", label), &sz, |b, &sz| {
                b.iter(|| {
                    scan_plan_chunks(&z_stateful, CHUNKED_TOTAL, sz, &ctx, &mut out_4m);
                    black_box(&out_4m[0]);
                })
            });
        }
        g.finish();
    }
}

fn main() {
    let fx = BenchFixtures::new();
    run_diagnostics_and_verify(&fx);

    let mut criterion = Criterion::default().configure_from_args();
    bench_workloads(&mut criterion, &fx);
    criterion.final_summary();
}
