//! True Sans-I/O streaming DEFLATE / Zlib decompression reader ([`FlateStreamReader`]) with a
//! shared sparse seek checkpoint table ([`DeflateSeekIndex`]: `zran` block-boundary snapshots +
//! `inflateCopy` giant-block fallback + frontier singleflight) and bounded in-memory helper
//! ([`decompress_flate_bytes`]).

use std::fmt;
use std::sync::{Arc, Weak};

use anymount_core::{
    BlobExecutor, BlobPlan, BlobReader, BoxFuture, Bytes, CancelToken, IoCtx, MaybeAsync,
    ReadIntoOut, VfsError, VfsResult,
};
use flate_seek::{Checkpoint, Flush, Framing, SeekInflater, Status};
use parking_lot::Mutex;

use crate::READ_AHEAD_BYTES;
use crate::cache::{DecodedEntryCache, SeekIndexKey};

const SKIP_SCRATCH_BYTES: usize = 64 * 1024;
const MIN_CHECKPOINT_STRIDE: u64 = 4 * 1024 * 1024;
const EST_CHECKPOINT_BYTES: usize = 48 * 1024;
const MAX_CHECKPOINTS_PER_STREAM: usize = 256;

/// Compression framing supported by [`FlateStreamReader`] and [`decompress_flate_bytes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlateKind {
    RawDeflate,
    Zlib,
}

impl From<FlateKind> for Framing {
    #[inline]
    fn from(kind: FlateKind) -> Self {
        match kind {
            FlateKind::RawDeflate => Framing::RawDeflate,
            FlateKind::Zlib => Framing::Zlib,
        }
    }
}

struct IndexInner {
    checkpoints: Vec<Arc<Checkpoint>>,
    approx_bytes: usize,
    active_leader: bool,
    /// Cancelled & swapped whenever a new checkpoint is recorded or the frontier leader finishes.
    progress: CancelToken,
}

/// Shared sparse seek checkpoint table for a single DEFLATE/Zlib stream, safely shared across
/// all open handles via [`DecodedEntryCache`].
///
/// - Captures lightweight `zran` (`<= 32 KiB`) block-boundary checkpoints every `stride` bytes
///   using `Z_BLOCK` only when crossing a target offset (zero overhead on sequential spans).
/// - Automatically falls back to an `inflateCopy` mid-block snapshot if a pathological stream goes
///   a full extra `stride` past the target without encountering any DEFLATE block boundary.
/// - Coordinates concurrent cold forward skips past the indexed frontier (leader-follower
///   singleflight) so simultaneous readers (e.g. Explorer + Defender) never duplicate a multi-GB
///   linear scan from byte 0.
pub struct DeflateSeekIndex {
    stride: u64,
    max_checkpoints: usize,
    inner: Mutex<IndexInner>,
    pool_hook: Option<(Weak<DecodedEntryCache>, SeekIndexKey)>,
}

impl fmt::Debug for DeflateSeekIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let g = self.inner.lock();
        f.debug_struct("DeflateSeekIndex")
            .field("stride", &self.stride)
            .field("checkpoints", &g.checkpoints.len())
            .field("approx_bytes", &(128 + g.approx_bytes))
            .field("active_leader", &g.active_leader)
            .finish()
    }
}

struct FrontierGuard {
    index: Arc<DeflateSeekIndex>,
}

impl Drop for FrontierGuard {
    fn drop(&mut self) {
        let wake = {
            let mut g = self.index.inner.lock();
            g.active_leader = false;
            std::mem::replace(&mut g.progress, CancelToken::new())
        };
        wake.cancel();
    }
}

enum FrontierAction {
    Proceed(Option<FrontierGuard>),
    Wait(CancelToken),
}

impl DeflateSeekIndex {
    /// Computes adaptive `(stride, max_checkpoints)` for `uncompressed_size` under `budget_bytes`,
    /// returning `None` when indexing is disabled or the entry cannot reach even one checkpoint.
    pub(crate) fn plan_geometry(uncompressed_size: u64, budget_bytes: usize) -> Option<(u64, usize)> {
        if budget_bytes == 0 || uncompressed_size <= MIN_CHECKPOINT_STRIDE {
            return None;
        }
        let max_index_bytes = budget_bytes / 2;
        if max_index_bytes < 64 * 1024 {
            return None;
        }
        let max_checkpoints =
            (max_index_bytes / EST_CHECKPOINT_BYTES).min(MAX_CHECKPOINTS_PER_STREAM);
        let stride = uncompressed_size
            .div_ceil(max_checkpoints as u64)
            .max(MIN_CHECKPOINT_STRIDE);
        if uncompressed_size <= stride {
            return None;
        }
        Some((stride, max_checkpoints))
    }

    fn build(
        stride: u64,
        max_checkpoints: usize,
        pool_hook: Option<(Weak<DecodedEntryCache>, SeekIndexKey)>,
    ) -> Self {
        Self {
            stride: stride.max(64 * 1024),
            max_checkpoints: max_checkpoints.max(1),
            inner: Mutex::new(IndexInner {
                checkpoints: Vec::new(),
                approx_bytes: 0,
                active_leader: false,
                progress: CancelToken::new(),
            }),
            pool_hook,
        }
    }

    /// Creates a standalone seek index with explicit `stride` and `max_checkpoints` (useful for
    /// tests or custom callers outside `ArchivePool`).
    pub fn new(stride: u64, max_checkpoints: usize) -> Arc<Self> {
        Arc::new(Self::build(stride, max_checkpoints, None))
    }

    pub(crate) fn new_attached(
        stride: u64,
        max_checkpoints: usize,
        pool: Weak<DecodedEntryCache>,
        key: SeekIndexKey,
    ) -> Self {
        Self::build(stride, max_checkpoints, Some((pool, key)))
    }

    /// Approximate memory footprint in bytes (struct overhead + stored checkpoints).
    pub fn approx_bytes(&self) -> usize {
        128 + self.inner.lock().approx_bytes
    }

    /// Number of recorded checkpoints so far.
    pub fn checkpoint_count(&self) -> usize {
        self.inner.lock().checkpoints.len()
    }

    /// Returns `true` if at least one `inflateCopy` mid-block fallback checkpoint was captured.
    pub fn has_state_copy_checkpoint(&self) -> bool {
        self.inner
            .lock()
            .checkpoints
            .iter()
            .any(|cp| !cp.is_block_boundary())
    }

    /// Returns the checkpoint with the largest `out_offset <= offset`, if any.
    pub(crate) fn nearest_checkpoint(&self, offset: u64) -> Option<Arc<Checkpoint>> {
        let g = self.inner.lock();
        let pos = g.checkpoints.partition_point(|cp| cp.out_offset() <= offset);
        (pos > 0).then(|| Arc::clone(&g.checkpoints[pos - 1]))
    }

    /// Returns the next uncompressed offset at which a reader should attempt to capture a
    /// checkpoint, or `None` if this index has reached `max_checkpoints`.
    fn next_capture_target(&self, current_out: u64) -> Option<u64> {
        let g = self.inner.lock();
        if g.checkpoints.len() >= self.max_checkpoints {
            return None;
        }
        let base = g.checkpoints.last().map_or(0, |cp| cp.out_offset());
        Some(base.saturating_add(self.stride).max(current_out))
    }

    /// Records `cp` (unless saturated or within half a stride of the previous checkpoint) and
    /// computes the next capture target under the same lock, strictly advancing past `cur_out`.
    fn record_checkpoint_and_next(
        self: &Arc<Self>,
        cp: Option<Checkpoint>,
        cur_out: u64,
    ) -> Option<u64> {
        let mut wake = None;
        let (inserted, next_target) = {
            let mut g = self.inner.lock();
            let inserted = if let Some(cp) = cp
                && g.checkpoints.len() < self.max_checkpoints
            {
                let last_out = g.checkpoints.last().map_or(0, |c| c.out_offset());
                if cp.out_offset() > last_out.saturating_add(self.stride / 2) {
                    g.approx_bytes = g.approx_bytes.saturating_add(cp.approx_bytes());
                    g.checkpoints.push(Arc::new(cp));
                    wake = Some(std::mem::replace(&mut g.progress, CancelToken::new()));
                    true
                } else {
                    false
                }
            } else {
                false
            };
            let next_target = if g.checkpoints.len() >= self.max_checkpoints {
                None
            } else {
                let base = g.checkpoints.last().map_or(0, |c| c.out_offset());
                let min_next = cur_out.saturating_add(self.stride);
                Some(base.saturating_add(self.stride).max(min_next))
            };
            (inserted, next_target)
        };
        if let Some(tok) = wake {
            tok.cancel();
        }
        if inserted
            && let Some((weak_pool, key)) = &self.pool_hook
            && let Some(pool) = weak_pool.upgrade()
        {
            pool.refresh_seek_index_weight(*key, Arc::clone(self));
        }
        next_target
    }

    fn record_seek_hit(&self) {
        if let Some((weak_pool, _)) = &self.pool_hook
            && let Some(pool) = weak_pool.upgrade()
        {
            pool.record_seek_hit();
        }
    }

    /// Coordinates concurrent cold forward skips past the indexed frontier so only one leader
    /// linearly scans unindexed regions while concurrent followers wait for checkpoints.
    fn try_claim_frontier(
        self: &Arc<Self>,
        offset: u64,
        live_cursor_pos: Option<u64>,
    ) -> FrontierAction {
        if let Some(pos) = live_cursor_pos
            && pos <= offset
            && offset.saturating_sub(pos) <= self.stride
        {
            return FrontierAction::Proceed(None);
        }
        let mut g = self.inner.lock();
        if g.checkpoints.len() >= self.max_checkpoints {
            return FrontierAction::Proceed(None);
        }
        let max_out = g.checkpoints.last().map_or(0, |cp| cp.out_offset());
        if offset.saturating_sub(max_out) <= self.stride {
            return FrontierAction::Proceed(None);
        }
        if !g.active_leader {
            g.active_leader = true;
            FrontierAction::Proceed(Some(FrontierGuard {
                index: Arc::clone(self),
            }))
        } else {
            FrontierAction::Wait(g.progress.clone())
        }
    }
}

enum FlateStep {
    Done,
    NeedInput { in_offset: u64, len: usize },
}

enum FlateInput {
    Owned(Vec<u8>),
    Shared(Bytes),
}

impl FlateInput {
    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(v) => v,
            Self::Shared(b) => b,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    fn clear(&mut self) {
        match self {
            Self::Owned(v) => v.clear(),
            Self::Shared(b) => *b = Bytes::new(),
        }
    }

    #[inline]
    fn drain_prefix(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        match self {
            Self::Owned(v) => {
                v.drain(..n);
            }
            Self::Shared(b) => {
                *b = b.slice(n..);
            }
        }
    }

    fn make_owned_mut(&mut self) -> &mut Vec<u8> {
        if let Self::Shared(b) = self {
            let owned = if b.is_empty() {
                Vec::new()
            } else {
                b.to_vec()
            };
            *self = Self::Owned(owned);
        }
        match self {
            Self::Owned(v) => v,
            Self::Shared(_) => unreachable!(),
        }
    }
}

/// Pure Sans-I/O streaming DEFLATE / Zlib state machine powered by `flate_seek::SeekInflater`
/// (zero `std::io::Read`, zero `blocking::unblock`, and agnostic to sync vs async upstreams).
struct SansIoFlateState {
    inflater: SeekInflater,
    in_offset: u64,
    in_buf: FlateInput,
    in_pos: usize,
    in_eof: bool,
    stream_end: bool,
    next_cp_target: Option<u64>,
}

impl SansIoFlateState {
    #[inline]
    fn out_pos(&self) -> u64 {
        self.inflater.total_out()
    }

    fn new(kind: FlateKind, seek_index: Option<&DeflateSeekIndex>) -> VfsResult<Self> {
        let inflater = SeekInflater::new(kind.into())
            .map_err(|e| VfsError::corrupt_archive(format!("inflate init error: {e}")))?;
        Ok(Self {
            inflater,
            in_offset: 0,
            in_buf: FlateInput::Owned(Vec::new()),
            in_pos: 0,
            in_eof: false,
            stream_end: false,
            next_cp_target: seek_index.and_then(|idx| idx.next_capture_target(0)),
        })
    }

    fn from_checkpoint(
        cp: &Checkpoint,
        seek_index: Option<&DeflateSeekIndex>,
    ) -> VfsResult<Self> {
        let inflater = SeekInflater::from_checkpoint(cp)
            .map_err(|e| VfsError::corrupt_archive(format!("inflate checkpoint restore error: {e}")))?;
        let out_pos = cp.out_offset();
        Ok(Self {
            inflater,
            in_offset: cp.in_offset(),
            in_buf: FlateInput::Owned(Vec::new()),
            in_pos: 0,
            in_eof: false,
            stream_end: false,
            next_cp_target: seek_index.and_then(|idx| idx.next_capture_target(out_pos)),
        })
    }

    fn refresh_cp_target(&mut self, seek_index: Option<&DeflateSeekIndex>) {
        let cur = self.out_pos();
        self.next_cp_target = seek_index.and_then(|idx| idx.next_capture_target(cur));
    }

    fn feed_input(&mut self, chunk: Bytes) {
        if chunk.is_empty() {
            self.in_eof = true;
            return;
        }
        self.in_offset = self.in_offset.saturating_add(chunk.len() as u64);
        if self.in_pos >= self.in_buf.len() {
            // Zero-copy & zero-alloc fast path: take ownership of the incoming `Bytes` directly.
            self.in_buf = FlateInput::Shared(chunk);
            self.in_pos = 0;
        } else {
            self.in_buf.drain_prefix(self.in_pos);
            self.in_pos = 0;
            self.in_buf.make_owned_mut().extend_from_slice(&chunk);
        }
    }

    fn request_more(&mut self, compressed_size: u64) -> Option<FlateStep> {
        let avail = compressed_size.saturating_sub(self.in_offset);
        if avail == 0 {
            self.in_eof = true;
            return None;
        }
        if self.in_pos > 0 {
            self.in_buf.drain_prefix(self.in_pos);
            self.in_pos = 0;
        }
        Some(FlateStep::NeedInput {
            in_offset: self.in_offset,
            len: avail.min(READ_AHEAD_BYTES as u64) as usize,
        })
    }

    fn step(
        &mut self,
        compressed_size: u64,
        target_offset: u64,
        out: &mut [u8],
        out_filled: &mut usize,
        skip_scratch: &mut Vec<u8>,
        seek_index: Option<&Arc<DeflateSeekIndex>>,
    ) -> VfsResult<FlateStep> {
        loop {
            if *out_filled >= out.len() || self.stream_end {
                return Ok(FlateStep::Done);
            }

            if self.in_pos >= self.in_buf.len()
                && !self.in_eof
                && let Some(need) = self.request_more(compressed_size)
            {
                return Ok(need);
            }

            let cur_out = self.out_pos();
            let want_cp = seek_index.is_some()
                && self.next_cp_target.is_some_and(|t| cur_out >= t);
            let input = &self.in_buf.as_slice()[self.in_pos..];
            let flush = if self.in_eof && input.is_empty() {
                Flush::Sync
            } else if want_cp {
                Flush::Block
            } else {
                Flush::None
            };

            let skipping = cur_out < target_offset;
            let outcome = if skipping {
                let skip_step = (target_offset - cur_out).min(SKIP_SCRATCH_BYTES as u64) as usize;
                if skip_scratch.len() < skip_step {
                    skip_scratch.resize(skip_step, 0);
                }
                self.inflater
                    .step(input, &mut skip_scratch[..skip_step], flush)
            } else {
                self.inflater.step(input, &mut out[*out_filled..], flush)
            }
            .map_err(|e| VfsError::corrupt_archive(format!("stream inflate error: {e}")))?;

            if !skipping {
                *out_filled += outcome.produced;
            }
            self.in_pos += outcome.consumed;

            if self.in_pos >= self.in_buf.len() {
                self.in_buf.clear();
                self.in_pos = 0;
            }

            if want_cp
                && outcome.status != Status::StreamEnd
                && let Some(index) = seek_index
            {
                let cur_out = self.out_pos();
                if outcome.block_boundary {
                    if outcome.is_last_block {
                        // Past the final block boundary: disable Z_BLOCK so next step finishes.
                        self.next_cp_target = None;
                    } else {
                        let cp = if outcome.unconsumed_bits < 8 {
                            self.inflater
                                .capture_block_checkpoint(outcome.unconsumed_bits)
                        } else {
                            self.inflater.capture_state_checkpoint()
                        }
                        .ok();
                        self.next_cp_target = index.record_checkpoint_and_next(cp, cur_out);
                    }
                } else if let Some(target) = self.next_cp_target
                    && cur_out >= target.saturating_add(index.stride)
                {
                    // Giant single-block fallback (`inflateCopy`): no block boundary appeared over
                    // a full extra `stride`, so capture a full mid-block decoder snapshot.
                    let cp = self.inflater.capture_state_checkpoint().ok();
                    self.next_cp_target = index.record_checkpoint_and_next(cp, cur_out);
                }
            }

            match outcome.status {
                Status::StreamEnd => {
                    self.stream_end = true;
                    return Ok(FlateStep::Done);
                }
                Status::Ok => {}
                Status::BufError if outcome.consumed == 0 && outcome.produced == 0 => {
                    if self.in_eof {
                        self.stream_end = true;
                        return Ok(FlateStep::Done);
                    }
                    if let Some(need) = self.request_more(compressed_size) {
                        return Ok(need);
                    }
                }
                Status::BufError => {}
            }
        }
    }
}

/// True Sans-I/O streaming DEFLATE / Zlib [`BlobReader`]:
/// - Drives `flate_seek::SeekInflater` (`zlib-rs`) directly against `BlobExecutor` (`read_into` on
///   sync fast paths, `read_owned` on async paths): zero `blocking::unblock`, zero extra threads.
/// - Sync `read_into` inflates straight into caller `dst: &mut [u8]` while reusing the live
///   compressed `in_buf` across calls (skipping allocates a transient buffer capped at 64 KiB).
/// - Async upstreams and frontier waits suspend natively on `.await` with zero blocked threads.
/// - Retains an active live cursor across sequential reads and optionally attaches a cross-handle
///   shared [`DeflateSeekIndex`] (with `zran` block checkpoints, `inflateCopy` giant-block
///   fallback, and frontier singleflight) for fast random seeks across multi-GB archives.
#[derive(Clone)]
pub struct FlateStreamReader {
    compressed_plan: BlobPlan,
    compressed_size: u64,
    kind: FlateKind,
    uncompressed_size: u64,
    live_state: Arc<Mutex<Option<SansIoFlateState>>>,
    seek_index: Option<Arc<DeflateSeekIndex>>,
}

enum PrepareState {
    Ready(SansIoFlateState, Option<FrontierGuard>),
    Wait(Arc<DeflateSeekIndex>, CancelToken),
}

impl fmt::Debug for FlateStreamReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pos = self.live_state.lock().as_ref().map(SansIoFlateState::out_pos);
        f.debug_struct("FlateStreamReader")
            .field("kind", &self.kind)
            .field("compressed_size", &self.compressed_size)
            .field("uncompressed_size", &self.uncompressed_size)
            .field("active_pos", &pos)
            .field("has_seek_index", &self.seek_index.is_some())
            .finish()
    }
}

impl FlateStreamReader {
    pub fn new(
        compressed_plan: BlobPlan,
        compressed_size: u64,
        kind: FlateKind,
        uncompressed_size: u64,
    ) -> Self {
        Self {
            compressed_plan,
            compressed_size,
            kind,
            uncompressed_size,
            live_state: Arc::new(Mutex::new(None)),
            seek_index: None,
        }
    }

    /// Attaches a shared sparse seek checkpoint table (e.g. from [`DecodedEntryCache`]).
    pub fn with_seek_index(mut self, seek_index: Option<Arc<DeflateSeekIndex>>) -> Self {
        self.seek_index = seek_index;
        self
    }

    /// Resolves or creates a shared seek index in `pool` for `key` (sized for `self.uncompressed_size`)
    /// and attaches it to this reader.
    pub fn with_pooled_seek_index(
        self,
        pool: &Arc<DecodedEntryCache>,
        key: SeekIndexKey,
    ) -> Self {
        let seek_index = pool.get_or_create_seek_index(key, self.uncompressed_size);
        self.with_seek_index(seek_index)
    }

    /// Fast-paths exact sequential continuation on `live_state`, otherwise claims the shared
    /// seek frontier (if any) and returns the closest starting state for `offset`.
    fn prepare_state(&self, offset: u64) -> VfsResult<PrepareState> {
        let live_pos = {
            let mut g = self.live_state.lock();
            if g.as_ref().is_some_and(|s| s.out_pos() == offset) {
                return Ok(PrepareState::Ready(
                    g.take().expect("checked is_some"),
                    None,
                ));
            }
            g.as_ref().map(SansIoFlateState::out_pos)
        };

        let frontier_guard = if let Some(ref index) = self.seek_index {
            match index.try_claim_frontier(offset, live_pos) {
                FrontierAction::Proceed(g) => g,
                FrontierAction::Wait(wait_tok) => {
                    return Ok(PrepareState::Wait(Arc::clone(index), wait_tok));
                }
            }
        } else {
            None
        };

        Ok(PrepareState::Ready(self.take_state(offset)?, frontier_guard))
    }

    /// Picks the closest starting state for `offset`:
    /// - Compares the handle's parked `live_state` (if `<= offset`) against the nearest checkpoint
    ///   in `seek_index` (if `<= offset`) and resumes from whichever is closer to `offset`.
    /// - Falls back to a fresh inflater at offset 0 when neither precedes `offset`.
    fn take_state(&self, offset: u64) -> VfsResult<SansIoFlateState> {
        let best_cp = self
            .seek_index
            .as_ref()
            .and_then(|idx| idx.nearest_checkpoint(offset));
        let cp_out = best_cp.as_ref().map_or(0, |cp| cp.out_offset());

        let parked = self.live_state.lock().take();
        if let Some(mut s) = parked
            && s.out_pos() <= offset
            && s.out_pos() >= cp_out
        {
            s.refresh_cp_target(self.seek_index.as_deref());
            return Ok(s);
        }

        if let Some(cp) = best_cp {
            if let Some(ref idx) = self.seek_index {
                idx.record_seek_hit();
            }
            return SansIoFlateState::from_checkpoint(&cp, self.seek_index.as_deref());
        }

        SansIoFlateState::new(self.kind, self.seek_index.as_deref())
    }

    fn park_if_live(&self, state: SansIoFlateState) {
        if !state.stream_end && state.out_pos() < self.uncompressed_size {
            let mut g = self.live_state.lock();
            if g.is_none() {
                *g = Some(state);
            }
        }
    }

    async fn drive_async_inflate(
        &self,
        ctx: &IoCtx,
        offset: u64,
        mut state: SansIoFlateState,
        mut out: Vec<u8>,
        mut out_filled: usize,
        mut skip_scratch: Vec<u8>,
    ) -> VfsResult<Bytes> {
        loop {
            ctx.cancel.check()?;
            match state.step(
                self.compressed_size,
                offset,
                &mut out,
                &mut out_filled,
                &mut skip_scratch,
                self.seek_index.as_ref(),
            )? {
                FlateStep::Done => {
                    out.truncate(out_filled);
                    self.park_if_live(state);
                    return Ok(Bytes::from(out));
                }
                FlateStep::NeedInput { in_offset, len } => {
                    let chunk =
                        BlobExecutor::read_owned(&self.compressed_plan, ctx, in_offset, len)
                            .await?;
                    state.feed_input(chunk);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resume_async(
        &self,
        ctx: &IoCtx,
        offset: u64,
        mut state: SansIoFlateState,
        out: Vec<u8>,
        out_filled: usize,
        skip_scratch: Vec<u8>,
        first_fut: BoxFuture<'static, VfsResult<Bytes>>,
        frontier_guard: Option<FrontierGuard>,
    ) -> BoxFuture<'static, VfsResult<Bytes>> {
        let reader = self.clone();
        let ctx = ctx.clone();
        Box::pin(async move {
            let _guard = frontier_guard;
            state.feed_input(first_fut.await?);
            reader
                .drive_async_inflate(&ctx, offset, state, out, out_filled, skip_scratch)
                .await
        })
    }

    fn read_owned_after_wait(
        &self,
        ctx: IoCtx,
        offset: u64,
        want: usize,
        index: Arc<DeflateSeekIndex>,
        mut wait_tok: CancelToken,
    ) -> BoxFuture<'static, VfsResult<Bytes>> {
        let reader = self.clone();
        Box::pin(async move {
            let _guard = loop {
                futures_lite::future::or(wait_tok.cancelled(), ctx.cancel.cancelled()).await;
                ctx.cancel.check()?;
                let live_pos = reader.live_state.lock().as_ref().map(SansIoFlateState::out_pos);
                match index.try_claim_frontier(offset, live_pos) {
                    FrontierAction::Proceed(g) => break g,
                    FrontierAction::Wait(next) => wait_tok = next,
                }
            };

            let state = reader.take_state(offset)?;
            reader
                .drive_async_inflate(&ctx, offset, state, vec![0u8; want], 0, Vec::new())
                .await
        })
    }
}

impl BlobReader for FlateStreamReader {
    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 || offset >= self.uncompressed_size || self.compressed_size == 0 {
            return MaybeAsync::ready(Ok(Bytes::new()));
        }
        let want = self
            .uncompressed_size
            .saturating_sub(offset)
            .min(len as u64) as usize;

        let (mut state, frontier_guard) = match self.prepare_state(offset) {
            Ok(PrepareState::Ready(s, g)) => (s, g),
            Ok(PrepareState::Wait(index, wait_tok)) => {
                return MaybeAsync::from_boxed(self.read_owned_after_wait(
                    ctx.clone(),
                    offset,
                    want,
                    index,
                    wait_tok,
                ));
            }
            Err(e) => return MaybeAsync::ready(Err(e)),
        };
        let mut out = vec![0u8; want];
        let mut out_filled = 0usize;
        let mut skip_scratch = Vec::new();

        loop {
            if let Err(e) = ctx.cancel.check() {
                return MaybeAsync::ready(Err(e));
            }
            match state.step(
                self.compressed_size,
                offset,
                &mut out,
                &mut out_filled,
                &mut skip_scratch,
                self.seek_index.as_ref(),
            ) {
                Ok(FlateStep::Done) => {
                    out.truncate(out_filled);
                    self.park_if_live(state);
                    return MaybeAsync::ready(Ok(Bytes::from(out)));
                }
                Ok(FlateStep::NeedInput { in_offset, len }) => {
                    match BlobExecutor::read_owned(&self.compressed_plan, ctx, in_offset, len)
                        .try_into_ready()
                    {
                        Ok(Ok(chunk)) => state.feed_input(chunk),
                        Ok(Err(e)) => return MaybeAsync::ready(Err(e)),
                        Err(first_fut) => {
                            return MaybeAsync::from_boxed(self.resume_async(
                                ctx,
                                offset,
                                state,
                                out,
                                out_filled,
                                skip_scratch,
                                first_fut,
                                frontier_guard,
                            ));
                        }
                    }
                }
                Err(e) => return MaybeAsync::ready(Err(e)),
            }
        }
    }

    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        ctx.cancel.check()?;
        if dst.is_empty() || offset >= self.uncompressed_size || self.compressed_size == 0 {
            return Ok(ReadIntoOut::Filled(0));
        }
        let want = self
            .uncompressed_size
            .saturating_sub(offset)
            .min(dst.len() as u64) as usize;

        let (mut state, frontier_guard) = match self.prepare_state(offset)? {
            PrepareState::Ready(s, g) => (s, g),
            PrepareState::Wait(index, wait_tok) => {
                return Ok(ReadIntoOut::Pending(self.read_owned_after_wait(
                    ctx.clone(),
                    offset,
                    want,
                    index,
                    wait_tok,
                )));
            }
        };
        let mut out_filled = 0usize;
        let mut skip_scratch = Vec::new();

        loop {
            ctx.cancel.check()?;
            match state.step(
                self.compressed_size,
                offset,
                &mut dst[..want],
                &mut out_filled,
                &mut skip_scratch,
                self.seek_index.as_ref(),
            )? {
                FlateStep::Done => {
                    self.park_if_live(state);
                    return Ok(ReadIntoOut::Filled(out_filled));
                }
                FlateStep::NeedInput { in_offset, len } => {
                    let in_buf = state.in_buf.make_owned_mut();
                    let prev = in_buf.len();
                    in_buf.resize(prev + len, 0);
                    match BlobExecutor::read_into(
                        &self.compressed_plan,
                        ctx,
                        in_offset,
                        &mut in_buf[prev..prev + len],
                    )? {
                        ReadIntoOut::Filled(n) => {
                            in_buf.truncate(prev + n);
                            if n == 0 {
                                state.in_eof = true;
                            } else {
                                state.in_offset = state.in_offset.saturating_add(n as u64);
                            }
                        }
                        ReadIntoOut::Pending(first_fut) => {
                            in_buf.truncate(prev);
                            let mut out = vec![0u8; want];
                            out[..out_filled].copy_from_slice(&dst[..out_filled]);
                            return Ok(ReadIntoOut::Pending(self.resume_async(
                                ctx,
                                offset,
                                state,
                                out,
                                out_filled,
                                skip_scratch,
                                first_fut,
                                frontier_guard,
                            )));
                        }
                    }
                }
            }
        }
    }
}

/// Decompresses an in-memory raw DEFLATE or Zlib payload up to `max_bytes`.
pub fn decompress_flate_bytes(
    kind: FlateKind,
    compressed: &[u8],
    max_bytes: usize,
) -> VfsResult<Vec<u8>> {
    let label = match kind {
        FlateKind::RawDeflate => "inflate_bytes",
        FlateKind::Zlib => "zlib_bytes",
    };
    let mut inflater = SeekInflater::new(kind.into())
        .map_err(|e| VfsError::corrupt_archive(format!("{label} init failed: {e}")))?;
    let mut in_pos = 0usize;
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];

    loop {
        let input = &compressed[in_pos..];
        let flush = if input.is_empty() {
            Flush::Finish
        } else {
            Flush::None
        };
        let outcome = inflater
            .step(input, &mut chunk, flush)
            .map_err(|e| VfsError::corrupt_archive(format!("{label} failed: {e}")))?;
        in_pos += outcome.consumed;
        if outcome.produced > 0 {
            if out.len().saturating_add(outcome.produced) > max_bytes {
                return Err(VfsError::corrupt_archive(format!(
                    "{label} exceeded {max_bytes} byte safety limit"
                )));
            }
            out.extend_from_slice(&chunk[..outcome.produced]);
        }
        match outcome.status {
            Status::StreamEnd => return Ok(out),
            Status::Ok => {}
            Status::BufError if outcome.consumed == 0 && outcome.produced == 0 => {
                return Err(VfsError::corrupt_archive(format!(
                    "{label} failed: truncated compressed stream"
                )));
            }
            Status::BufError => {}
        }
    }
}
