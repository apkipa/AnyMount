use std::fmt;
use std::sync::Arc;

use crate::async_util::{BoxFuture, IoCtx, MaybeAsync, TryJoinAll};
use crate::error::{VfsError, VfsErrorKind, VfsResult};
use crate::kernel::{InPlaceKernel, KernelChain};
use crate::node::{MutableBlobHandle, WriteOffset};

const LIVE_EOF_INITIAL_CHUNK: usize = 64 * 1024;
const MAX_TRANSFORM_WINDOW: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadSpan {
    pub offset: u64,
    pub len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeLen {
    Exact(u64),
    /// Unclamped pass-through up to live EOF (so concurrent/external appends stay visible).
    LiveToEof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalRange {
    pub base_offset: u64,
    pub len: RangeLen,
}

impl LogicalRange {
    pub const FULL_LIVE: Self = Self {
        base_offset: 0,
        len: RangeLen::LiveToEof,
    };

    pub const fn exact(base_offset: u64, len: u64) -> Self {
        Self {
            base_offset,
            len: RangeLen::Exact(len),
        }
    }

    /// Composes `self` followed by a sub-slice `sub`. Out-of-bounds slices clamp to `Exact(0)`.
    pub const fn subrange(self, sub: LogicalRange) -> Self {
        let Some(new_base) = self.base_offset.checked_add(sub.base_offset) else {
            return Self::exact(u64::MAX, 0);
        };
        let new_len = match (self.len, sub.len) {
            (RangeLen::LiveToEof, sub_len) => sub_len,
            (RangeLen::Exact(outer), RangeLen::LiveToEof) => {
                RangeLen::Exact(outer.saturating_sub(sub.base_offset))
            }
            (RangeLen::Exact(outer), RangeLen::Exact(inner)) => {
                let avail = outer.saturating_sub(sub.base_offset);
                RangeLen::Exact(if avail < inner { avail } else { inner })
            }
        };
        Self {
            base_offset: new_base,
            len: new_len,
        }
    }
}

/// Single physical upstream span requested by a `GatherTransform`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatherRead {
    pub upstream_idx: usize,
    pub span: ReadSpan,
}

/// Level 2 Sans-I/O Gather-Scatter transform unifying:
/// - Seekable block codecs (Zstd / LZ4 / BGZF / AES-CBC / AES-XTS / AES-GCM)
/// - Channel/Endian swaps (`BGRA <-> RGBA`, `u16`/`u32` byte swap)
/// - Planar <-> Interleaved & multi-file channel merge (`R+G+B`, `L+R`, `binary_patch`)
/// - 2D/3D GPU texture swizzling (Morton Z-order / Tegra Block-Linear / PS4 GNF)
/// - Pure-compute Wasmtime custom transforms (zero async/I/O boilerplate in plugins!)
///
/// TODO(v0.2): Currently has 0 production operator callers (covered by architecture tests and
/// `gather_transform_eval` bench). Keep for future block/2D/multi-input transforms, or extract a
/// shared generic `SansIoDriver<S>` if stateful streaming operators (like `FlateStreamLeaf`)
/// proliferate.
pub trait GatherTransform: Send + Sync {
    fn logical_size(&self) -> u64;
    /// Hard OOM / zip-bomb / read-amplification cap on total bytes fetched per read window.
    fn max_gather_bytes(&self) -> usize;
    /// Maximum byte gap between two spans on the same upstream that the executor may bridge into a
    /// single upstream read (never exceeding `max_gather_bytes()`). Default `0` merges only
    /// overlapping or strictly adjacent spans; fragmented 2D/scatter transforms may opt in (e.g.
    /// `4096`) to prevent tiny spans from exploding OS syscalls.
    fn coalesce_gap_bytes(&self) -> u64 {
        0
    }
    /// Phase 1 (pure math): appends all required upstream spans for `[offset, offset + len)`.
    /// Emitting 0 reads represents a purely sparse/synthetic region (0 upstream I/O).
    fn plan_gather(&self, offset: u64, len: usize, out: &mut Vec<GatherRead>) -> VfsResult<()>;
    /// Phase 2 (pure CPU/SIMD): receives `fetched` aligned 1:1 with `plan_gather`'s output order
    /// and writes decoded/swizzled logical bytes into `dst`, returning bytes written.
    fn execute(&self, offset: u64, fetched: &[&[u8]], dst: &mut [u8]) -> VfsResult<usize>;
}

/// Contiguous segment entry for `ExtentTable` (`source == None` denotes a sparse zero hole).
#[derive(Clone)]
pub struct ExtentSegment {
    pub len: u64,
    pub source: Option<Arc<BlobPlan>>,
}

impl fmt::Debug for ExtentSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtentSegment")
            .field("len", &self.len)
            .field("is_sparse", &self.source.is_none())
            .finish()
    }
}

/// Validated prefix-indexed extent table enabling O(log N) segment lookup.
#[derive(Clone)]
pub struct ExtentTable {
    segments: Arc<[ExtentSegment]>,
    starts: Arc<[u64]>,
    total_len: u64,
}

impl fmt::Debug for ExtentTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtentTable")
            .field("segment_count", &self.segments.len())
            .field("total_len", &self.total_len)
            .finish()
    }
}

impl ExtentTable {
    pub fn try_new(raw_segments: Vec<ExtentSegment>) -> VfsResult<Self> {
        let mut segments = Vec::with_capacity(raw_segments.len());
        let mut starts = Vec::with_capacity(raw_segments.len());
        let mut acc = 0u64;
        for seg in raw_segments {
            if seg.len == 0 {
                continue;
            }
            let next = acc.checked_add(seg.len).ok_or_else(|| {
                VfsError::new(VfsErrorKind::InvalidPath, "extent table total length overflow")
            })?;
            starts.push(acc);
            segments.push(seg);
            acc = next;
        }
        Ok(Self {
            segments: Arc::from(segments),
            starts: Arc::from(starts),
            total_len: acc,
        })
    }

    pub fn total_len(&self) -> u64 {
        self.total_len
    }

    fn locate(&self, offset: u64) -> Option<(usize, u64)> {
        if offset >= self.total_len || self.segments.is_empty() {
            return None;
        }
        let idx = self.starts.partition_point(|&start| start <= offset) - 1;
        Some((idx, offset - self.starts[idx]))
    }
}

/// Synchronous direct-write leaf: writes straight into caller-borrowed `&mut [u8]`
/// (zero heap allocation, zero copy, impossible to leak borrowed pointers into async Proactors).
///
/// Contract: must fill `dst` completely unless EOF is reached (short read implies EOF;
/// implementations handle `EINTR`/partial low-level reads internally).
pub trait SyncBlobLeaf: Send + Sync {
    fn read_at(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize>;
}

/// Asynchronous owned-buffer leaf: always yields owned `Vec<u8>` (naturally safe for
/// IOCP / `io_uring` / HTTP / S3; IOCP Page Cache hits may return `MaybeAsync::Ready` with zero boxing).
///
/// Contract: must return `len` bytes unless EOF is reached (short read implies EOF).
///
/// TODO(v0.2): Evaluate upgrading the owned read output from `Vec<u8>` to `Bytes` (or a
/// pooled owned buffer backed by `Bytes::from_owner`) so empty-kernel reads hitting
/// `BlobLeaf::Memory` / `CachedBlobLeaf` can hand zero-copy slices directly to async sinks
/// (`dav-server` / `fuse3`) and avoid per-request `Vec` allocation churn under high concurrency.
pub trait AsyncBlobLeaf: Send + Sync {
    fn read_at(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>>;

    /// Optional direct-write fast path for synchronous sinks (`Dokany` / `fuser` / `BlobExecutor::read_into`).
    /// Leaves that can serve hits or sync misses directly into `dst` (e.g. `BlockCache`) override
    /// this to avoid allocating an intermediate `Vec<u8>` bounce buffer and extra memcpy.
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        ReadIntoOut::from_maybe_async(self.read_at(ctx, offset, dst.len()), dst)
    }
}

#[derive(Clone)]
enum BlobLeaf {
    Memory(Arc<[u8]>),
    Sync(Arc<dyn SyncBlobLeaf>),
    Async(Arc<dyn AsyncBlobLeaf>),
}

impl fmt::Debug for BlobLeaf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory(b) => f.debug_tuple("Memory").field(&b.len()).finish(),
            Self::Sync(_) => f.write_str("Sync(..)"),
            Self::Async(_) => f.write_str("Async(..)"),
        }
    }
}

#[derive(Clone)]
enum BlobSource {
    Leaf(BlobLeaf),
    Extents(ExtentTable),
    Transform {
        upstreams: Arc<[Arc<BlobPlan>]>,
        op: Arc<dyn GatherTransform>,
    },
}

impl fmt::Debug for BlobSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Leaf(leaf) => f.debug_tuple("Leaf").field(leaf).finish(),
            Self::Extents(t) => f.debug_tuple("Extents").field(t).finish(),
            Self::Transform { upstreams, op } => f
                .debug_struct("Transform")
                .field("upstream_count", &upstreams.len())
                .field("logical_size", &op.logical_size())
                .finish(),
        }
    }
}

/// Immutable, cheaply cloneable, random-access flattened read plan.
/// Private fields enforce phase-bias compensation and algebraic kernel folding.
#[derive(Debug, Clone)]
pub struct BlobPlan {
    source: BlobSource,
    range: LogicalRange,
    kernels: KernelChain,
}

impl BlobPlan {
    pub fn from_memory(bytes: Arc<[u8]>) -> Self {
        let len = bytes.len() as u64;
        Self {
            source: BlobSource::Leaf(BlobLeaf::Memory(bytes)),
            range: LogicalRange::exact(0, len),
            kernels: KernelChain::new(),
        }
    }

    pub fn from_sync_leaf(leaf: Arc<dyn SyncBlobLeaf>, range: LogicalRange) -> Self {
        Self {
            source: BlobSource::Leaf(BlobLeaf::Sync(leaf)),
            range,
            kernels: KernelChain::new(),
        }
    }

    pub fn from_async_leaf(leaf: Arc<dyn AsyncBlobLeaf>, range: LogicalRange) -> Self {
        Self {
            source: BlobSource::Leaf(BlobLeaf::Async(leaf)),
            range,
            kernels: KernelChain::new(),
        }
    }

    pub fn from_extents(table: ExtentTable) -> Self {
        let len = table.total_len();
        Self {
            source: BlobSource::Extents(table),
            range: LogicalRange::exact(0, len),
            kernels: KernelChain::new(),
        }
    }

    pub fn from_transform(upstreams: Arc<[Arc<BlobPlan>]>, op: Arc<dyn GatherTransform>) -> Self {
        let len = op.logical_size();
        Self {
            source: BlobSource::Transform { upstreams, op },
            range: LogicalRange::exact(0, len),
            kernels: KernelChain::new(),
        }
    }

    pub fn range(&self) -> LogicalRange {
        self.range
    }

    pub fn kernel_count(&self) -> usize {
        self.kernels.len()
    }

    /// Composes a logical sub-slice onto this plan, shifting all kernel `offset_bias` values.
    pub fn subrange(&self, sub: LogicalRange) -> VfsResult<Self> {
        let new_range = self.range.subrange(sub);
        let new_kernels = self.kernels.shift_bias(sub.base_offset)?;
        Ok(Self {
            source: self.source.clone(),
            range: new_range,
            kernels: new_kernels,
        })
    }

    /// Appends an in-place kernel anchored at the current plan's logical offset `0`.
    pub fn with_kernel(&self, kernel: Arc<dyn InPlaceKernel>) -> Self {
        let mut kernels = self.kernels.clone();
        kernels.push(kernel);
        Self {
            source: self.source.clone(),
            range: self.range,
            kernels,
        }
    }
}

/// Sync-sink return type with zero illegal states: either `dst` is already filled in-place,
/// or an async future producing owned `Vec<u8>` is returned (e.g. `STATUS_PENDING` / `block_on`).
pub enum ReadIntoOut {
    Filled(usize),
    Pending(BoxFuture<'static, VfsResult<Vec<u8>>>),
}

impl ReadIntoOut {
    /// Adapts an owned-buffer `MaybeAsync` read into `ReadIntoOut`:
    /// copies `Ready(Ok(bytes))` into `dst` inline, surfaces `Ready(Err(e))` immediately,
    /// and forwards `Pending(fut)` unchanged.
    pub fn from_maybe_async(
        ma: MaybeAsync<VfsResult<Vec<u8>>>,
        dst: &mut [u8],
    ) -> VfsResult<Self> {
        match ma.try_into_ready() {
            Ok(Ok(bytes)) => {
                let n = bytes.len().min(dst.len());
                dst[..n].copy_from_slice(&bytes[..n]);
                Ok(Self::Filled(n))
            }
            Ok(Err(e)) => Err(e),
            Err(fut) => Ok(Self::Pending(fut)),
        }
    }
}

impl fmt::Debug for ReadIntoOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Filled(n) => f.debug_tuple("Filled").field(n).finish(),
            Self::Pending(_) => f.write_str("Pending(..)"),
        }
    }
}

/// Unified pure-Rust executor for `BlobPlan` across Sync, Async, Extents, and GatherTransform graphs.
#[derive(Debug, Clone, Copy)]
pub struct BlobExecutor;

impl BlobExecutor {
    /// Entry point for synchronous thread-pool sinks (WinFsp / Dokany / fuser).
    /// Pure Memory/Sync plans write directly into `dst` with 0 heap allocation and 0 copies.
    pub fn read_into(
        plan: &BlobPlan,
        ctx: &IoCtx,
        offset: u64,
        dst: &mut [u8],
    ) -> VfsResult<ReadIntoOut> {
        ctx.cancel.check()?;
        let Some((phys_offset, take)) = clamp_read(plan.range, offset, dst.len()) else {
            return Ok(ReadIntoOut::Filled(0));
        };
        if take == 0 {
            return Ok(ReadIntoOut::Filled(0));
        }

        match &plan.source {
            BlobSource::Leaf(BlobLeaf::Memory(bytes)) => {
                let n = read_memory_slice(bytes, phys_offset, &mut dst[..take]);
                plan.kernels.apply(offset, &mut dst[..n]);
                Ok(ReadIntoOut::Filled(n))
            }
            BlobSource::Leaf(BlobLeaf::Sync(leaf)) => {
                let n = leaf.read_at(ctx, phys_offset, &mut dst[..take])?.min(take);
                plan.kernels.apply(offset, &mut dst[..n]);
                Ok(ReadIntoOut::Filled(n))
            }
            BlobSource::Leaf(BlobLeaf::Async(leaf)) => {
                match leaf.read_into(ctx, phys_offset, &mut dst[..take])? {
                    ReadIntoOut::Filled(n) => {
                        let n = n.min(take);
                        plan.kernels.apply(offset, &mut dst[..n]);
                        Ok(ReadIntoOut::Filled(n))
                    }
                    ReadIntoOut::Pending(fut) => {
                        let kernels = plan.kernels.clone();
                        Ok(ReadIntoOut::Pending(Box::pin(async move {
                            let mut vec = fut.await?;
                            vec.truncate(take);
                            kernels.apply(offset, &mut vec);
                            Ok(vec)
                        })))
                    }
                }
            }
            BlobSource::Extents(table) => {
                Self::read_extents_into(plan, table, ctx, offset, phys_offset, &mut dst[..take])
            }
            BlobSource::Transform { upstreams, op } => Self::read_transform_into(
                plan,
                upstreams,
                op,
                ctx,
                offset,
                phys_offset,
                &mut dst[..take],
            ),
        }
    }

    /// Entry point for asynchronous event-loop sinks (WebDAV / NFSv3 / fuse3).
    ///
    /// TODO(v0.2): Consider evolving owned output from `Vec<u8>` to `Bytes` / pooled buffer
    /// (see [`AsyncBlobLeaf`]) if async throughput profiling shows copy or allocator pressure.
    pub fn read_owned(
        plan: &BlobPlan,
        ctx: &IoCtx,
        offset: u64,
        len: usize,
    ) -> MaybeAsync<VfsResult<Vec<u8>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let Some((phys_offset, take)) = clamp_read(plan.range, offset, len) else {
            return MaybeAsync::ready(Ok(Vec::new()));
        };
        if take == 0 {
            return MaybeAsync::ready(Ok(Vec::new()));
        }

        match &plan.source {
            BlobSource::Leaf(BlobLeaf::Memory(bytes)) => {
                let Ok(start) = usize::try_from(phys_offset) else {
                    return MaybeAsync::ready(Ok(Vec::new()));
                };
                let start = start.min(bytes.len());
                let end = start.saturating_add(take).min(bytes.len());
                let mut out = bytes[start..end].to_vec();
                plan.kernels.apply(offset, &mut out);
                MaybeAsync::ready(Ok(out))
            }
            BlobSource::Leaf(BlobLeaf::Sync(leaf)) => {
                let res = read_sync_leaf_owned(
                    leaf.as_ref(),
                    ctx,
                    phys_offset,
                    take,
                    matches!(plan.range.len, RangeLen::LiveToEof),
                );
                match res {
                    Ok(mut out) => {
                        plan.kernels.apply(offset, &mut out);
                        MaybeAsync::ready(Ok(out))
                    }
                    Err(e) => MaybeAsync::ready(Err(e)),
                }
            }
            BlobSource::Leaf(BlobLeaf::Async(leaf)) => finish_async_leaf_read(
                leaf.read_at(ctx, phys_offset, take),
                &plan.kernels,
                offset,
                take,
            ),
            BlobSource::Extents(table) => {
                let cap = if matches!(plan.range.len, RangeLen::LiveToEof) {
                    (take as u64).min(table.total_len().saturating_sub(phys_offset)) as usize
                } else {
                    take
                };
                let mut buf = vec![0u8; cap];
                match Self::read_extents_into(plan, table, ctx, offset, phys_offset, &mut buf) {
                    Ok(ReadIntoOut::Filled(n)) => {
                        buf.truncate(n);
                        MaybeAsync::ready(Ok(buf))
                    }
                    Ok(ReadIntoOut::Pending(fut)) => MaybeAsync::from_boxed(fut),
                    Err(e) => MaybeAsync::ready(Err(e)),
                }
            }
            BlobSource::Transform { upstreams, op } => {
                let avail = op.logical_size().saturating_sub(phys_offset);
                let cap = (take as u64).min(avail) as usize;
                if cap == 0 {
                    return MaybeAsync::ready(Ok(Vec::new()));
                }
                let mut buf = vec![0u8; cap];
                match Self::read_transform_into(
                    plan,
                    upstreams,
                    op,
                    ctx,
                    offset,
                    phys_offset,
                    &mut buf,
                ) {
                    Ok(ReadIntoOut::Filled(n)) => {
                        buf.truncate(n);
                        MaybeAsync::ready(Ok(buf))
                    }
                    Ok(ReadIntoOut::Pending(fut)) => MaybeAsync::from_boxed(fut),
                    Err(e) => MaybeAsync::ready(Err(e)),
                }
            }
        }
    }

    /// Streams all bytes from `plan` into `dst` (starting at offset 0) in 64 KiB chunks.
    pub async fn copy_to_mutable(
        plan: &BlobPlan,
        dst: &dyn MutableBlobHandle,
        ctx: &IoCtx,
    ) -> VfsResult<u64> {
        const COPY_CHUNK_SIZE: usize = 64 * 1024;
        let mut offset = 0u64;
        loop {
            ctx.cancel.check()?;
            let chunk = Self::read_owned(plan, ctx, offset, COPY_CHUNK_SIZE).await?;
            if chunk.is_empty() {
                break;
            }
            let len = chunk.len();
            let written = dst.write_owned(ctx, WriteOffset::At(offset), chunk).await?;
            if written != len {
                return Err(VfsError::new(
                    VfsErrorKind::Io,
                    format!("short write during blob copy: wrote {written} of {len} bytes"),
                ));
            }
            offset += written as u64;
        }
        Ok(offset)
    }

    fn read_extents_into(
        plan: &BlobPlan,
        table: &ExtentTable,
        ctx: &IoCtx,
        logical_offset: u64,
        phys_offset: u64,
        dst: &mut [u8],
    ) -> VfsResult<ReadIntoOut> {
        let Some(mut cursor) = ExtentCursor::new(table, phys_offset, dst.len()) else {
            return Ok(ReadIntoOut::Filled(0));
        };
        let mut written = 0usize;

        while let Some(step) = cursor.next_step(table, written) {
            ctx.cancel.check()?;
            match step {
                ExtentStep::Zero { take } => {
                    dst[written..written + take].fill(0);
                    written += take;
                }
                ExtentStep::Read {
                    child,
                    offset,
                    take,
                } => match Self::read_into(child, ctx, offset, &mut dst[written..written + take])? {
                    ReadIntoOut::Filled(n) => {
                        written += n;
                        if n < take {
                            break;
                        }
                    }
                    ReadIntoOut::Pending(first_fut) => {
                        let mut out = Vec::with_capacity(cursor.target_len);
                        out.extend_from_slice(&dst[..written]);
                        let table = table.clone();
                        let ctx = ctx.clone();
                        let kernels = plan.kernels.clone();
                        return Ok(ReadIntoOut::Pending(Box::pin(async move {
                            let first_bytes = first_fut.await?;
                            let n = first_bytes.len().min(take);
                            out.extend_from_slice(&first_bytes[..n]);
                            if n == take {
                                while let Some(next) = cursor.next_step(&table, out.len()) {
                                    ctx.cancel.check()?;
                                    match next {
                                        ExtentStep::Zero { take } => {
                                            out.resize(out.len() + take, 0);
                                        }
                                        ExtentStep::Read {
                                            child,
                                            offset,
                                            take,
                                        } => {
                                            let chunk =
                                                Self::read_owned(child, &ctx, offset, take).await?;
                                            let got = chunk.len().min(take);
                                            out.extend_from_slice(&chunk[..got]);
                                            if got < take {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            kernels.apply(logical_offset, &mut out);
                            Ok(out)
                        })));
                    }
                },
            }
        }

        plan.kernels.apply(logical_offset, &mut dst[..written]);
        Ok(ReadIntoOut::Filled(written))
    }

    fn read_transform_into(
        plan: &BlobPlan,
        upstreams: &Arc<[Arc<BlobPlan>]>,
        op: &Arc<dyn GatherTransform>,
        ctx: &IoCtx,
        logical_offset: u64,
        phys_offset: u64,
        dst: &mut [u8],
    ) -> VfsResult<ReadIntoOut> {
        let avail = op.logical_size().saturating_sub(phys_offset);
        let total_take = (dst.len() as u64).min(avail) as usize;
        if total_take == 0 {
            return Ok(ReadIntoOut::Filled(0));
        }

        let mut written = 0usize;
        while let Some((win_phys, win_len)) = next_transform_window(phys_offset, total_take, written)
        {
            ctx.cancel.check()?;
            match execute_transform_window(
                upstreams,
                op,
                ctx,
                win_phys,
                &mut dst[written..written + win_len],
            )? {
                ReadIntoOut::Filled(n) => {
                    written += n;
                    if n < win_len {
                        break;
                    }
                }
                ReadIntoOut::Pending(first_win_fut) => {
                    let kernels = plan.kernels.clone();
                    if written == 0 && win_len == total_take {
                        return Ok(ReadIntoOut::Pending(Box::pin(async move {
                            let mut out = first_win_fut.await?;
                            out.truncate(win_len);
                            kernels.apply(logical_offset, &mut out);
                            Ok(out)
                        })));
                    }
                    let mut out = Vec::with_capacity(total_take);
                    out.extend_from_slice(&dst[..written]);
                    let upstreams = Arc::clone(upstreams);
                    let op = Arc::clone(op);
                    let ctx = ctx.clone();
                    return Ok(ReadIntoOut::Pending(Box::pin(async move {
                        let first_chunk = first_win_fut.await?;
                        let got = first_chunk.len().min(win_len);
                        out.extend_from_slice(&first_chunk[..got]);
                        if got == win_len {
                            while let Some((next_phys, next_len)) =
                                next_transform_window(phys_offset, total_take, out.len())
                            {
                                ctx.cancel.check()?;
                                let chunk = execute_transform_window_owned(
                                    &upstreams,
                                    &op,
                                    &ctx,
                                    next_phys,
                                    next_len,
                                )
                                .await?;
                                let n = chunk.len().min(next_len);
                                out.extend_from_slice(&chunk[..n]);
                                if n < next_len {
                                    break;
                                }
                            }
                        }
                        kernels.apply(logical_offset, &mut out);
                        Ok(out)
                    })));
                }
            }
        }

        plan.kernels.apply(logical_offset, &mut dst[..written]);
        Ok(ReadIntoOut::Filled(written))
    }
}

#[derive(Debug, Clone, Copy)]
struct MergedSpan {
    upstream_idx: usize,
    offset: u64,
    len: usize,
    slab_off: usize,
}

#[derive(Debug, Clone, Copy)]
struct SliceRef {
    merged_idx: usize,
    sub_offset: usize,
    len: usize,
}

/// Per-upstream span coalescer merging overlapping, adjacent, and opt-in `<= max_gap` spans
/// while enforcing `max_gather_bytes` and laying out one contiguous slab offset per merged span.
fn coalesce_gather_reads(
    reads: &[GatherRead],
    upstream_count: usize,
    max_gather_bytes: usize,
    max_gap: u64,
) -> VfsResult<(Vec<MergedSpan>, Vec<Option<SliceRef>>, usize)> {
    if reads.is_empty() {
        return Ok((Vec::new(), Vec::new(), 0));
    }

    let mut indexed: Vec<(usize, usize, u64, u64)> = Vec::with_capacity(reads.len());
    for (orig_idx, r) in reads.iter().enumerate() {
        if r.upstream_idx >= upstream_count {
            return Err(VfsError::corrupt_archive(
                "GatherRead upstream_idx out of bounds",
            ));
        }
        if r.span.len == 0 {
            continue;
        }
        let end = r.span.offset.checked_add(r.span.len).ok_or_else(|| {
            VfsError::corrupt_archive("GatherRead span end overflows u64")
        })?;
        indexed.push((orig_idx, r.upstream_idx, r.span.offset, end));
    }

    let mut slice_map = vec![None; reads.len()];
    if indexed.is_empty() {
        return Ok((Vec::new(), slice_map, 0));
    }

    indexed.sort_unstable_by_key(|&(_, u, start, end)| (u, start, end));

    let mut merged: Vec<MergedSpan> = Vec::new();
    let mut total_bytes = 0usize;

    let mut cur_u = indexed[0].1;
    let mut cur_start = indexed[0].2;
    let mut cur_end = indexed[0].3;
    let mut group_start = 0usize;

    let flush_group = |merged: &mut Vec<MergedSpan>,
                       slice_map: &mut [Option<SliceRef>],
                       total_bytes: &mut usize,
                       u: usize,
                       start: u64,
                       end: u64,
                       group: &[(usize, usize, u64, u64)]|
     -> VfsResult<()> {
        let len = usize::try_from(end - start).map_err(|_| {
            VfsError::corrupt_archive("coalesced GatherRead span overflows usize")
        })?;
        let slab_off = *total_bytes;
        *total_bytes = slab_off
            .checked_add(len)
            .filter(|&tot| tot <= max_gather_bytes)
            .ok_or_else(|| {
                VfsError::corrupt_archive("GatherTransform exceeded max_gather_bytes budget")
            })?;
        let merged_idx = merged.len();
        merged.push(MergedSpan {
            upstream_idx: u,
            offset: start,
            len,
            slab_off,
        });
        for &(orig_idx, _, s, e) in group {
            slice_map[orig_idx] = Some(SliceRef {
                merged_idx,
                sub_offset: (s - start) as usize,
                len: (e - s) as usize,
            });
        }
        Ok(())
    };

    for i in 1..indexed.len() {
        let (_, u, start, end) = indexed[i];
        let can_merge = if u == cur_u && start <= cur_end {
            true
        } else if u == cur_u && max_gap > 0 && start <= cur_end.saturating_add(max_gap) {
            let bridged_end = cur_end.max(end);
            usize::try_from(bridged_end - cur_start)
                .ok()
                .and_then(|span_len| total_bytes.checked_add(span_len))
                .is_some_and(|tot| tot <= max_gather_bytes)
        } else {
            false
        };
        if can_merge {
            cur_end = cur_end.max(end);
        } else {
            flush_group(
                &mut merged,
                &mut slice_map,
                &mut total_bytes,
                cur_u,
                cur_start,
                cur_end,
                &indexed[group_start..i],
            )?;
            cur_u = u;
            cur_start = start;
            cur_end = end;
            group_start = i;
        }
    }
    flush_group(
        &mut merged,
        &mut slice_map,
        &mut total_bytes,
        cur_u,
        cur_start,
        cur_end,
        &indexed[group_start..],
    )?;

    Ok((merged, slice_map, total_bytes))
}

#[allow(clippy::too_many_arguments)]
fn finish_transform_execute(
    op: &dyn GatherTransform,
    phys_offset: u64,
    merged: &[MergedSpan],
    slab: &[u8],
    async_start: usize,
    async_bufs: &[Vec<u8>],
    slice_map: &[Option<SliceRef>],
    dst: &mut [u8],
) -> VfsResult<usize> {
    let mut fetched: Vec<&[u8]> = Vec::with_capacity(slice_map.len());
    for entry in slice_map {
        match entry {
            None => fetched.push(&[]),
            Some(sr) => {
                let buf: &[u8] = if sr.merged_idx < async_start {
                    let m = &merged[sr.merged_idx];
                    &slab[m.slab_off..m.slab_off + m.len]
                } else {
                    &async_bufs[sr.merged_idx - async_start]
                };
                let end = sr.sub_offset + sr.len;
                if end > buf.len() {
                    return Err(VfsError::corrupt_archive(
                        "truncated upstream span in GatherTransform",
                    ));
                }
                fetched.push(&buf[sr.sub_offset..end]);
            }
        }
    }
    let written = op.execute(phys_offset, &fetched, dst)?;
    if written > dst.len() {
        return Err(VfsError::corrupt_archive(
            "GatherTransform::execute returned length exceeding dst",
        ));
    }
    Ok(written)
}

fn finish_async_leaf_read(
    ma: MaybeAsync<VfsResult<Vec<u8>>>,
    kernels: &KernelChain,
    offset: u64,
    take: usize,
) -> MaybeAsync<VfsResult<Vec<u8>>> {
    let apply = move |res: VfsResult<Vec<u8>>, kernels: &KernelChain| -> VfsResult<Vec<u8>> {
        let mut vec = res?;
        vec.truncate(take);
        kernels.apply(offset, &mut vec);
        Ok(vec)
    };
    match ma.try_into_ready() {
        Ok(res) => MaybeAsync::ready(apply(res, kernels)),
        Err(fut) => {
            let kernels = kernels.clone();
            MaybeAsync::pending(async move { apply(fut.await, &kernels) })
        }
    }
}

struct ExtentCursor {
    seg_idx: usize,
    seg_off: u64,
    target_len: usize,
}

enum ExtentStep<'a> {
    Zero {
        take: usize,
    },
    Read {
        child: &'a Arc<BlobPlan>,
        offset: u64,
        take: usize,
    },
}

impl ExtentCursor {
    fn new(table: &ExtentTable, phys_offset: u64, target_len: usize) -> Option<Self> {
        let (seg_idx, seg_off) = table.locate(phys_offset)?;
        Some(Self {
            seg_idx,
            seg_off,
            target_len,
        })
    }

    fn next_step<'a>(&mut self, table: &'a ExtentTable, written: usize) -> Option<ExtentStep<'a>> {
        if written >= self.target_len || self.seg_idx >= table.segments.len() {
            return None;
        }
        let seg = &table.segments[self.seg_idx];
        let seg_avail = seg.len - self.seg_off;
        let take = ((self.target_len - written) as u64).min(seg_avail) as usize;
        let offset = self.seg_off;
        self.seg_idx += 1;
        self.seg_off = 0;
        Some(match &seg.source {
            None => ExtentStep::Zero { take },
            Some(child) => ExtentStep::Read {
                child,
                offset,
                take,
            },
        })
    }
}

#[inline]
fn next_transform_window(phys_offset: u64, total_take: usize, written: usize) -> Option<(u64, usize)> {
    if written >= total_take {
        return None;
    }
    let win_len = (total_take - written).min(MAX_TRANSFORM_WINDOW);
    Some((phys_offset + written as u64, win_len))
}

fn execute_transform_window(
    upstreams: &Arc<[Arc<BlobPlan>]>,
    op: &Arc<dyn GatherTransform>,
    ctx: &IoCtx,
    phys_offset: u64,
    dst: &mut [u8],
) -> VfsResult<ReadIntoOut> {
    let mut reads = Vec::new();
    op.plan_gather(phys_offset, dst.len(), &mut reads)?;
    let (merged, slice_map, total_bytes) = coalesce_gather_reads(
        &reads,
        upstreams.len(),
        op.max_gather_bytes(),
        op.coalesce_gap_bytes(),
    )?;

    if merged.is_empty() {
        let n = finish_transform_execute(op.as_ref(), phys_offset, &[], &[], 0, &[], &slice_map, dst)?;
        return Ok(ReadIntoOut::Filled(n));
    }

    let mut slab = vec![0u8; total_bytes];
    for (idx, m) in merged.iter().enumerate() {
        ctx.cancel.check()?;
        let dst_slice = &mut slab[m.slab_off..m.slab_off + m.len];
        match BlobExecutor::read_into(&upstreams[m.upstream_idx], ctx, m.offset, dst_slice)? {
            ReadIntoOut::Filled(n) => {
                if n < m.len {
                    return Err(VfsError::corrupt_archive(
                        "truncated upstream span in GatherTransform",
                    ));
                }
            }
            ReadIntoOut::Pending(first_fut) => {
                // Release unused slab immediately if the very first span went async; otherwise
                // keep the populated sync prefix `0..idx` and fetch `idx..` concurrently.
                let slab_prefix = if idx == 0 { Vec::new() } else { slab };
                let upstreams = Arc::clone(upstreams);
                let op = Arc::clone(op);
                let ctx = ctx.clone();
                let dst_len = dst.len();
                return Ok(ReadIntoOut::Pending(Box::pin(async move {
                    let mut futs: Vec<BoxFuture<'static, VfsResult<Vec<u8>>>> =
                        Vec::with_capacity(merged.len() - idx);
                    futs.push(first_fut);
                    for next in &merged[idx + 1..] {
                        ctx.cancel.check()?;
                        let ma = BlobExecutor::read_owned(
                            &upstreams[next.upstream_idx],
                            &ctx,
                            next.offset,
                            next.len,
                        );
                        futs.push(match ma.try_into_ready() {
                            Ok(res) => Box::pin(std::future::ready(res)),
                            Err(fut) => fut,
                        });
                    }
                    let async_bufs = TryJoinAll::new(futs).await?;
                    for (buf, span) in async_bufs.iter().zip(&merged[idx..]) {
                        if buf.len() < span.len {
                            return Err(VfsError::corrupt_archive(
                                "truncated upstream span in GatherTransform",
                            ));
                        }
                    }
                    let mut out = vec![0u8; dst_len];
                    let n = finish_transform_execute(
                        op.as_ref(),
                        phys_offset,
                        &merged,
                        &slab_prefix,
                        idx,
                        &async_bufs,
                        &slice_map,
                        &mut out,
                    )?;
                    out.truncate(n);
                    Ok(out)
                })));
            }
        }
    }

    let n = finish_transform_execute(
        op.as_ref(),
        phys_offset,
        &merged,
        &slab,
        merged.len(),
        &[],
        &slice_map,
        dst,
    )?;
    Ok(ReadIntoOut::Filled(n))
}

async fn execute_transform_window_owned(
    upstreams: &Arc<[Arc<BlobPlan>]>,
    op: &Arc<dyn GatherTransform>,
    ctx: &IoCtx,
    phys_offset: u64,
    win_len: usize,
) -> VfsResult<Vec<u8>> {
    let mut out = vec![0u8; win_len];
    match execute_transform_window(upstreams, op, ctx, phys_offset, &mut out)? {
        ReadIntoOut::Filled(n) => {
            out.truncate(n);
            Ok(out)
        }
        ReadIntoOut::Pending(fut) => fut.await,
    }
}

fn clamp_read(range: LogicalRange, offset: u64, requested: usize) -> Option<(u64, usize)> {
    let phys_offset = range.base_offset.checked_add(offset)?;
    let take = match range.len {
        RangeLen::Exact(exact_len) => {
            if offset >= exact_len {
                return Some((phys_offset, 0));
            }
            (exact_len - offset).min(requested as u64) as usize
        }
        RangeLen::LiveToEof => requested,
    };
    Some((phys_offset, take))
}

fn read_memory_slice(bytes: &[u8], phys_offset: u64, dst: &mut [u8]) -> usize {
    let Ok(start) = usize::try_from(phys_offset) else {
        return 0;
    };
    if start >= bytes.len() {
        return 0;
    }
    let n = dst.len().min(bytes.len() - start);
    dst[..n].copy_from_slice(&bytes[start..start + n]);
    n
}

fn read_sync_leaf_owned(
    leaf: &dyn SyncBlobLeaf,
    ctx: &IoCtx,
    phys_offset: u64,
    take: usize,
    is_live_eof: bool,
) -> VfsResult<Vec<u8>> {
    if !is_live_eof || take <= LIVE_EOF_INITIAL_CHUNK {
        let mut buf = vec![0u8; take];
        let n = leaf.read_at(ctx, phys_offset, &mut buf)?.min(take);
        buf.truncate(n);
        return Ok(buf);
    }

    // Allocation guard for large LiveToEof read_owned calls on small files.
    let mut out = Vec::new();
    let mut cur_off = phys_offset;
    let mut chunk_size = LIVE_EOF_INITIAL_CHUNK;
    while out.len() < take {
        ctx.cancel.check()?;
        let step = (take - out.len()).min(chunk_size);
        let prev_len = out.len();
        out.resize(prev_len + step, 0);
        let n = leaf
            .read_at(ctx, cur_off, &mut out[prev_len..prev_len + step])?
            .min(step);
        out.truncate(prev_len + n);
        if n < step {
            break;
        }
        cur_off = cur_off.saturating_add(n as u64);
        chunk_size = (chunk_size * 2).min(1024 * 1024);
    }
    Ok(out)
}
