//! Streaming adapters for archive formats:
//! - [`BlobPlanReadSeek`]: read-ahead `Read + Seek` bridge over any random-access `BlobPlan`.
//! - [`SolidStreamPool`]: bounded stream-level live decompression cursor pool (used by 7z & RAR).
//! - [`ChannelStreamWriter`] / [`ChannelStreamReader`]: bounded pull-over-push channel adapter.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use anymount_core::{
    BlobExecutor, BlobFingerprint, BlobPlan, Bytes, CancelToken, IoCtx, ReadIntoOut, VfsError,
    VfsErrorKind, VfsResult,
};
use parking_lot::{Condvar, Mutex};
use tracing::debug;

use crate::{DEFAULT_SOLID_ORDER_GRACE_MS, READ_AHEAD_BYTES};
use crate::cache::{DecodedEntryCache, DecodedEntryKey};

const STREAM_CHANNEL_SLOTS: usize = 16;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_RECV_POLL_INTERVAL: Duration = Duration::from_millis(25);
const SKIP_SCRATCH_BYTES: usize = 64 * 1024;
const MAX_EAGER_TARGET_CACHE_BYTES: u64 = 4 * 1024 * 1024;

/// Read-ahead `Read + Seek` adapter over any random-access [`BlobPlan`] (local, memfs, XOR,
/// nested archive, remote) for synchronous archive parsers running on `blocking::unblock`.
pub struct BlobPlanReadSeek {
    plan: BlobPlan,
    ctx: IoCtx,
    size: u64,
    pos: u64,
    window_start: u64,
    window: Bytes,
}

impl fmt::Debug for BlobPlanReadSeek {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlobPlanReadSeek")
            .field("size", &self.size)
            .field("pos", &self.pos)
            .finish()
    }
}

fn map_vfs_io_err(e: VfsError) -> io::Error {
    if e.kind() == VfsErrorKind::Cancelled {
        io::Error::new(io::ErrorKind::Interrupted, e.to_string())
    } else {
        io::Error::other(e.to_string())
    }
}

/// Synchronously reads up to `dst.len()` bytes from `plan` at `offset`, driving `Pending`
/// async upstreams via `block_on` when necessary (for use inside `blocking::unblock` workers).
pub fn read_plan_blocking(
    plan: &BlobPlan,
    ctx: &IoCtx,
    offset: u64,
    dst: &mut [u8],
) -> io::Result<usize> {
    if dst.is_empty() {
        return Ok(0);
    }
    if ctx.cancel.is_cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    match BlobExecutor::read_into(plan, ctx, offset, dst).map_err(map_vfs_io_err)? {
        ReadIntoOut::Filled(n) => Ok(n),
        ReadIntoOut::Pending(fut) => {
            let data = futures_lite::future::block_on(fut).map_err(map_vfs_io_err)?;
            let n = data.len().min(dst.len());
            dst[..n].copy_from_slice(&data[..n]);
            Ok(n)
        }
    }
}

impl BlobPlanReadSeek {
    pub fn new(plan: BlobPlan, ctx: IoCtx, size: u64) -> Self {
        Self {
            plan,
            ctx,
            size,
            pos: 0,
            window_start: 0,
            window: Bytes::new(),
        }
    }
}

impl Read for BlobPlanReadSeek {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.size {
            return Ok(0);
        }
        if self.ctx.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }

        let win_end = self.window_start.saturating_add(self.window.len() as u64);
        if self.pos >= self.window_start && self.pos < win_end {
            let rel = (self.pos - self.window_start) as usize;
            let n = buf.len().min(self.window.len() - rel);
            buf[..n].copy_from_slice(&self.window[rel..rel + n]);
            self.pos += n as u64;
            return Ok(n);
        }

        let avail = self.size.saturating_sub(self.pos);
        if buf.len() >= READ_AHEAD_BYTES {
            let want = (buf.len() as u64).min(avail) as usize;
            let n = read_plan_blocking(&self.plan, &self.ctx, self.pos, &mut buf[..want])?;
            self.pos += n as u64;
            return Ok(n);
        }

        let fetch = avail.min(READ_AHEAD_BYTES as u64) as usize;
        let data = futures_lite::future::block_on(BlobExecutor::read_owned(
            &self.plan, &self.ctx, self.pos, fetch,
        ))
        .map_err(map_vfs_io_err)?;
        if data.is_empty() {
            return Ok(0);
        }
        let n = buf.len().min(data.len());
        buf[..n].copy_from_slice(&data[..n]);
        self.window_start = self.pos;
        self.window = data;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for BlobPlanReadSeek {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next: i128 = match pos {
            SeekFrom::Start(off) => off as i128,
            SeekFrom::Current(delta) => (self.pos as i128) + (delta as i128),
            SeekFrom::End(delta) => (self.size as i128) + (delta as i128),
        };
        if next < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before start of archive stream",
            ));
        }
        self.pos = u64::try_from(next).unwrap_or(u64::MAX);
        Ok(self.pos)
    }
}

/// Zero-copy slices `data[offset..offset + len]` clamped to bounds.
pub fn slice_bytes(data: &Bytes, offset: u64, len: usize) -> Bytes {
    let Ok(start) = usize::try_from(offset) else {
        return Bytes::new();
    };
    if start >= data.len() {
        return Bytes::new();
    }
    let end = start.saturating_add(len).min(data.len());
    data.slice(start..end)
}

fn read_exact_window(
    reader: &mut dyn Read,
    dst: &mut [u8],
    ctx: &IoCtx,
) -> io::Result<usize> {
    let mut filled = 0;
    while filled < dst.len() {
        if ctx.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = reader.read(&mut dst[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

fn read_vec(reader: &mut dyn Read, want: usize, ctx: &IoCtx) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; want];
    let filled = read_exact_window(reader, &mut out, ctx)?;
    out.truncate(filled);
    Ok(out)
}

fn skip_exact(
    reader: &mut dyn Read,
    mut skip_rem: u64,
    scratch: &mut Vec<u8>,
    ctx: &IoCtx,
) -> io::Result<u64> {
    let mut skipped = 0u64;
    let target_len = skip_rem.min(SKIP_SCRATCH_BYTES as u64) as usize;
    if scratch.len() < target_len {
        scratch.resize(target_len, 0);
    }
    while skip_rem > 0 {
        if ctx.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let step = skip_rem.min(scratch.len() as u64) as usize;
        let n = reader.read(&mut scratch[..step])?;
        if n == 0 {
            break;
        }
        skipped += n as u64;
        skip_rem -= n as u64;
    }
    Ok(skipped)
}

/// Metadata for one contiguous member slice inside a shared compression stream
/// (e.g. a 7z solid block or a solid RAR archive).
#[derive(Debug, Clone, Copy)]
pub struct SolidStreamSegment {
    pub entry_index: usize,
    pub stream_offset: u64,
    pub size: u64,
    pub cacheable: bool,
}

struct ActiveSolidStream<R> {
    stream_id: u64,
    reader: R,
    pos: u64,
}

struct InFlightStream {
    id: u64,
    stream_id: u64,
    target_end: u64,
    eager_key: Option<DecodedEntryKey>,
}

enum AcquireOutcome<'a, R> {
    Stream(ActiveSolidStream<R>, InFlightGuard<'a, R>),
    Cached(Bytes),
}

struct WaitingReader {
    id: u64,
    stream_id: u64,
    req_start: u64,
}

struct PoolInner<R> {
    idle: VecDeque<ActiveSolidStream<R>>,
    in_flight: Vec<InFlightStream>,
    waiters: Vec<WaitingReader>,
    next_id: u64,
}

impl<R> PoolInner<R> {
    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        id
    }

    fn remove_waiter(&mut self, id: u64) -> bool {
        if let Some(pos) = self.waiters.iter().position(|w| w.id == id) {
            self.waiters.swap_remove(pos);
            true
        } else {
            false
        }
    }

    fn remove_in_flight(&mut self, id: u64) {
        if let Some(pos) = self.in_flight.iter().position(|f| f.id == id) {
            self.in_flight.swap_remove(pos);
        }
    }
}

struct WaiterGuard<'a, R> {
    pool: &'a SolidStreamPool<R>,
    id: Option<u64>,
}

impl<R> Drop for WaiterGuard<'_, R> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let removed = self.pool.inner.lock().remove_waiter(id);
            if removed {
                self.pool.changed.notify_all();
            }
        }
    }
}

struct InFlightGuard<'a, R> {
    pool: &'a SolidStreamPool<R>,
    id: Option<u64>,
}

impl<R> InFlightGuard<'_, R> {
    fn finish_and_park(mut self, stream: Option<ActiveSolidStream<R>>) {
        let id = self.id.take();
        {
            let mut g = self.pool.inner.lock();
            if let Some(id) = id {
                g.remove_in_flight(id);
            }
            if let Some(s) = stream {
                while g.idle.len() >= self.pool.max_streams {
                    drop(g.idle.pop_front());
                }
                g.idle.push_back(s);
            }
        }
        self.pool.changed.notify_all();
    }
}

impl<R> Drop for InFlightGuard<'_, R> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.pool.inner.lock().remove_in_flight(id);
            self.pool.changed.notify_all();
        }
    }
}

/// Bounded pool of reusable live decompression streams keyed by physical stream ID
/// (`block_index` for 7z; `0` for solid RAR, `member_index` for non-solid RAR).
///
/// Treats every compression block/solid stream as **one continuous byte stream** across both
/// intra-file sequential reads and cross-file solid traversal:
/// - Coordinates pipelined/concurrent sequential reads on the same `stream_id` via ordered
///   in-flight cursor handoff (waiting readers hand off the live stream in ascending `req_start`
///   order rather than spawning duplicate decoders from offset 0).
/// - Briefly coalesces out-of-order mid-entry overlapped reads (`offset > 0` without an exact
///   contiguous idle cursor) so earlier chunks (`offset = 0` or the previous `block_cache` tile)
///   claim the hot cursor first without forcing a redundant stream restart.
/// - Preserves high-offset forward cursors across unrelated backward seeks (evicting strictly by
///   LRU only when `idle.len() >= max_streams`).
/// - Captures skipped small sibling segments into `DecodedEntryCache` as it advances through them
///   (zero extra decompression).
/// - Stops right at `req_end` and parks the live stream there for the next chunk or next file.
pub struct SolidStreamPool<R> {
    max_streams: usize,
    order_grace: Duration,
    inner: Mutex<PoolInner<R>>,
    changed: Condvar,
    opens: AtomicU64,
}

impl<R> fmt::Debug for SolidStreamPool<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let g = self.inner.lock();
        let active: Vec<(u64, u64)> = g.idle.iter().map(|s| (s.stream_id, s.pos)).collect();
        f.debug_struct("SolidStreamPool")
            .field("max_streams", &self.max_streams)
            .field("order_grace", &self.order_grace)
            .field("active", &active)
            .field("in_flight", &g.in_flight.len())
            .field("opens", &self.opens())
            .finish()
    }
}

impl<R> SolidStreamPool<R> {
    pub fn new(max_streams: usize) -> Self {
        Self::with_order_grace(
            max_streams,
            Duration::from_millis(DEFAULT_SOLID_ORDER_GRACE_MS),
        )
    }

    pub fn with_order_grace(max_streams: usize, order_grace: Duration) -> Self {
        Self {
            max_streams: max_streams.max(1),
            order_grace,
            inner: Mutex::new(PoolInner {
                idle: VecDeque::new(),
                in_flight: Vec::new(),
                waiters: Vec::new(),
                next_id: 1,
            }),
            changed: Condvar::new(),
            opens: AtomicU64::new(0),
        }
    }

    pub fn opens(&self) -> u64 {
        self.opens.load(Ordering::Relaxed)
    }

    /// Returns `true` if `stream_id` already has an idle or in-flight cursor within `max_gap`
    /// bytes behind `req_start` (used by seekable codecs such as multi-run LZMA2 to skip
    /// scanning/jumping when a hot sequential cursor is already right behind the read).
    pub fn has_near_cursor(&self, stream_id: u64, req_start: u64, max_gap: u64) -> bool {
        let min_pos = req_start.saturating_sub(max_gap);
        let g = self.inner.lock();
        g.idle
            .iter()
            .any(|s| s.stream_id == stream_id && s.pos >= min_pos && s.pos <= req_start)
            || g.in_flight.iter().any(|f| {
                f.stream_id == stream_id && f.target_end >= min_pos && f.target_end <= req_start
            })
    }
}

impl<R: Read> SolidStreamPool<R> {
    /// Acquires the best stream cursor for `(stream_id, req_start .. req_end)`, waiting briefly
    /// when a closer in-flight cursor is advancing toward `req_start`, when another reader is
    /// eagerly caching `target_key`, when an earlier sequential waiter is queued ahead of
    /// `req_start`, or briefly when a non-contiguous mid-entry read (`entry_offset > 0`) would
    /// otherwise skip past an idle cursor or open a redundant stream ahead of an overlapped burst.
    ///
    /// `seek_floor` (`<= req_start`) is the highest independently seekable checkpoint offset at or
    /// before `req_start` (e.g. an LZMA2 Reset-Chunk boundary, or `0` for non-seekable streams).
    /// Idle or in-flight cursors strictly behind `seek_floor` are skipped in favor of jumping
    /// directly to `seek_floor` via `open_at`, preserving lower sequential cursors intact.
    #[allow(clippy::too_many_arguments)]
    fn acquire_cursor<F>(
        &self,
        stream_id: u64,
        entry_offset: u64,
        req_start: u64,
        req_end: u64,
        seek_floor: u64,
        target_key: Option<DecodedEntryKey>,
        eager_key: Option<DecodedEntryKey>,
        decode_pool: &DecodedEntryCache,
        ctx: &IoCtx,
        open_at: F,
    ) -> VfsResult<AcquireOutcome<'_, R>>
    where
        F: FnOnce() -> VfsResult<(u64, R)>,
    {
        let seek_floor = seek_floor.min(req_start);
        let mut waiter = WaiterGuard {
            pool: self,
            id: None,
        };
        let mut waited = false;
        // Monotonic per-cursor-position grace deadline: only resets when `best_idle_pos`
        // strictly advances toward `req_start`, preventing livelock while allowing each
        // contiguous `block_cache` tile handoff to claim the cursor first.
        let mut grace_state: Option<(Option<u64>, Instant)> = None;

        let (active, flight_guard) = {
            let mut g = self.inner.lock();
            loop {
                ctx.cancel.check()?;
                if waited
                    && let Some(key) = target_key
                    && let Some(cached) = decode_pool.peek(key)
                {
                    let removed = waiter.id.take().is_some_and(|wid| g.remove_waiter(wid));
                    drop(g);
                    if removed {
                        self.changed.notify_all();
                    }
                    return Ok(AcquireOutcome::Cached(cached));
                }

                let eager_inflight = target_key
                    .is_some_and(|key| g.in_flight.iter().any(|f| f.eager_key == Some(key)));
                if eager_inflight {
                    waited = true;
                    self.changed.wait_for(&mut g, STREAM_RECV_POLL_INTERVAL);
                    continue;
                }

                let best_idle = g
                    .idle
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| {
                        s.stream_id == stream_id && s.pos >= seek_floor && s.pos <= req_start
                    })
                    .max_by_key(|(_, s)| s.pos)
                    .map(|(i, s)| (i, s.pos));
                let best_idle_pos = best_idle.map(|(_, pos)| pos);
                let best_inflight_end = g
                    .in_flight
                    .iter()
                    .filter(|f| {
                        f.stream_id == stream_id
                            && f.target_end >= seek_floor
                            && f.target_end <= req_start
                    })
                    .map(|f| f.target_end)
                    .max();

                let should_wait_inflight = match (best_inflight_end, best_idle_pos) {
                    (Some(inf_end), Some(idle_pos)) => inf_end > idle_pos,
                    (Some(_), None) => true,
                    (None, _) => false,
                };

                let floor = best_idle_pos.unwrap_or(seek_floor);
                let should_yield_to_earlier_waiter = !should_wait_inflight && {
                    let my_id = waiter.id;
                    g.waiters.iter().any(|w| {
                        Some(w.id) != my_id
                            && w.stream_id == stream_id
                            && w.req_start >= floor
                            && w.req_start < req_start
                    })
                };

                let grace_rem = if !self.order_grace.is_zero()
                    && !should_wait_inflight
                    && !should_yield_to_earlier_waiter
                    && entry_offset > 0
                    && best_idle_pos != Some(req_start)
                {
                    let now = Instant::now();
                    let deadline = match grace_state {
                        Some((prev_pos, dl)) if best_idle_pos <= prev_pos => dl,
                        _ => {
                            let dl = now + self.order_grace;
                            grace_state = Some((best_idle_pos, dl));
                            dl
                        }
                    };
                    deadline.checked_duration_since(now)
                } else {
                    None
                };

                if should_wait_inflight || should_yield_to_earlier_waiter || grace_rem.is_some() {
                    if waiter.id.is_none() {
                        let wid = g.alloc_id();
                        g.waiters.push(WaitingReader {
                            id: wid,
                            stream_id,
                            req_start,
                        });
                        waiter.id = Some(wid);
                    }
                    waited = true;
                    let timeout = grace_rem
                        .map_or(STREAM_RECV_POLL_INTERVAL, |r| {
                            r.min(STREAM_RECV_POLL_INTERVAL)
                        });
                    self.changed.wait_for(&mut g, timeout);
                    continue;
                }

                if !waited
                    && best_idle.is_none()
                    && let Some(key) = target_key
                    && let Some(cached) = decode_pool.peek(key)
                {
                    drop(g);
                    return Ok(AcquireOutcome::Cached(cached));
                }

                if let Some(wid) = waiter.id.take() {
                    g.remove_waiter(wid);
                }

                let claimed = best_idle.and_then(|(idx, _)| g.idle.remove(idx));
                let fid = g.alloc_id();
                g.in_flight.push(InFlightStream {
                    id: fid,
                    stream_id,
                    target_end: req_end,
                    eager_key,
                });
                break (
                    claimed,
                    InFlightGuard {
                        pool: self,
                        id: Some(fid),
                    },
                );
            }
        };

        let stream = match active {
            Some(cur) => cur,
            None => {
                let open_no = self.opens.fetch_add(1, Ordering::Relaxed) + 1;
                decode_pool.record_stream_open();
                let (start_pos, reader) = open_at()?;
                if start_pos > req_start {
                    return Err(VfsError::corrupt_archive(format!(
                        "archive seek stream started at {start_pos} past requested offset {req_start}"
                    )));
                }
                if start_pos > 0 {
                    decode_pool.record_seek_hit();
                }
                if tracing::enabled!(tracing::Level::DEBUG) {
                    let (idle_pos, inflight_ends): (Vec<u64>, Vec<u64>) = {
                        let g = self.inner.lock();
                        (
                            g.idle
                                .iter()
                                .filter(|s| s.stream_id == stream_id)
                                .map(|s| s.pos)
                                .collect(),
                            g.in_flight
                                .iter()
                                .filter(|f| f.stream_id == stream_id)
                                .map(|f| f.target_end)
                                .collect(),
                        )
                    };
                    debug!(
                        stream_id,
                        entry_offset,
                        req_start,
                        req_end,
                        start_pos,
                        open_no,
                        ?idle_pos,
                        ?inflight_ends,
                        "SolidStreamPool opening new stream"
                    );
                }
                ActiveSolidStream {
                    stream_id,
                    reader,
                    pos: start_pos,
                }
            }
        };

        Ok(AcquireOutcome::Stream(stream, flight_guard))
    }

    /// Shared core for `read_entry_into` (zero-copy into caller `&mut [u8]`) and
    /// `read_entry_window` (zero-copy `Bytes` return on cached / eager / full-entry paths).
    ///
    /// TODO(v0.2): Re-evaluate `SolidStreamPool`'s call surface (e.g. grouping read coordinates
    /// into a `SolidReadReq` value object and/or inverting `has_near_cursor` + `seek_floor` into
    /// a seek-callback) if a third solid/seekable driver (e.g. seekable `.tar.zst`/`.tar.xz`) is
    /// added. Keep pre-`unblock` / pre-seek `decode_pool.get()` outside the pool so hot hits skip
    /// thread dispatch and seek scans.
    #[allow(clippy::too_many_arguments)]
    fn read_entry_core<F, P>(
        &self,
        stream_id: u64,
        segments: &[SolidStreamSegment],
        target_seg_idx: usize,
        offset: u64,
        out_mode: ReadTarget<'_>,
        seek_floor: u64,
        decode_pool: &DecodedEntryCache,
        fingerprint: BlobFingerprint,
        ctx: &IoCtx,
        open_at: F,
        prepare: P,
    ) -> VfsResult<ReadOutcome>
    where
        F: FnOnce() -> VfsResult<(u64, R)>,
        P: FnOnce(&mut R),
    {
        let target = segments[target_seg_idx];
        let req_len = out_mode.len();
        if req_len == 0 || offset >= target.size {
            return Ok(out_mode.empty_outcome());
        }
        let want = target.size.saturating_sub(offset).min(req_len as u64) as usize;
        let req_start = target.stream_offset.saturating_add(offset);
        let max_cache_entry = decode_pool.budget_bytes() as u64;
        let eager_cache_cap = (max_cache_entry / 8).min(MAX_EAGER_TARGET_CACHE_BYTES);
        let eager_cache_target = target.cacheable
            && offset == 0
            && target.size <= eager_cache_cap
            && (want as u64) < target.size;
        let read_span_end = if eager_cache_target {
            target.stream_offset.saturating_add(target.size)
        } else {
            req_start.saturating_add(want as u64)
        };
        let stream_total_len = segments
            .last()
            .map(|s| s.stream_offset.saturating_add(s.size))
            .unwrap_or(0);

        let target_key = target.cacheable.then_some(DecodedEntryKey {
            fingerprint,
            entry_index: target.entry_index,
        });
        let eager_key = eager_cache_target.then_some(target_key).flatten();
        let (mut stream, flight_guard) = match self.acquire_cursor(
            stream_id,
            offset,
            req_start,
            read_span_end,
            seek_floor,
            target_key,
            eager_key,
            decode_pool,
            ctx,
            open_at,
        )? {
            AcquireOutcome::Stream(s, g) => (s, g),
            AcquireOutcome::Cached(cached) => {
                let slice = slice_bytes(&cached, offset, want);
                return Ok(match out_mode {
                    ReadTarget::Slice(dst) => {
                        let n = slice.len();
                        dst[..n].copy_from_slice(&slice);
                        ReadOutcome::Filled(n)
                    }
                    ReadTarget::Owned(_) => ReadOutcome::Owned(slice),
                });
            }
        };
        prepare(&mut stream.reader);

        let map_io_err = |e: io::Error| {
            if e.kind() == io::ErrorKind::Interrupted || ctx.cancel.is_cancelled() {
                VfsError::cancelled()
            } else if e.kind() == io::ErrorKind::PermissionDenied {
                VfsError::new(VfsErrorKind::PermissionDenied, e.to_string())
            } else {
                VfsError::corrupt_archive(format!("archive stream read failed: {e}"))
            }
        };

        // Advance from `stream.pos` to `req_start`, opportunistically capturing the closest
        // uncached predecessor segments right before `req_start` (tail window up to `solid_cap`
        // bytes) instead of filling the budget from `stream.pos` with distant unrelated entries.
        let solid_cap = decode_pool.solid_prefetch_cap();
        let mut skipped_cached: u64 = 0;

        if stream.pos < req_start {
            let mut skip_scratch = Vec::new();
            if max_cache_entry == 0 || solid_cap == 0 {
                let skip = req_start.saturating_sub(stream.pos);
                let skipped =
                    skip_exact(&mut stream.reader, skip, &mut skip_scratch, ctx).map_err(map_io_err)?;
                stream.pos = stream.pos.saturating_add(skipped);
                if skipped < skip {
                    return Ok(out_mode.empty_outcome());
                }
            } else {
                const MAX_TAIL_PROBE_SEGS: usize = 8192;
                let mut capture_from_pos = req_start;
                let mut planned_capture: u64 = 0;
                let mut probe_i = target_seg_idx;
                let mut probed = 0usize;
                while probe_i > 0 && probed < MAX_TAIL_PROBE_SEGS {
                    probe_i -= 1;
                    probed += 1;
                    let seg = segments[probe_i];
                    if seg.stream_offset < stream.pos {
                        break;
                    }
                    let seg_end = seg.stream_offset.saturating_add(seg.size);
                    if seg_end > req_start {
                        continue;
                    }
                    if !seg.cacheable || seg.size > solid_cap {
                        continue;
                    }
                    let seg_key = DecodedEntryKey {
                        fingerprint,
                        entry_index: seg.entry_index,
                    };
                    if decode_pool.contains(seg_key) {
                        continue;
                    }
                    if planned_capture.saturating_add(seg.size) > solid_cap {
                        break;
                    }
                    planned_capture = planned_capture.saturating_add(seg.size);
                    capture_from_pos = seg.stream_offset;
                }

                // Fast-skip everything ahead of the tail capture window in one pass without
                // polluting `decode_pool` or scanning per-segment metadata.
                if stream.pos < capture_from_pos {
                    let skip = capture_from_pos.saturating_sub(stream.pos);
                    let skipped = skip_exact(&mut stream.reader, skip, &mut skip_scratch, ctx)
                        .map_err(map_io_err)?;
                    stream.pos = stream.pos.saturating_add(skipped);
                    if skipped < skip {
                        return Ok(out_mode.empty_outcome());
                    }
                }

                let mut seg_i = segments
                    .partition_point(|s| s.stream_offset.saturating_add(s.size) <= stream.pos);
                while stream.pos < req_start {
                    ctx.cancel.check()?;
                    if seg_i < segments.len() {
                        let seg = segments[seg_i];
                        let seg_end = seg.stream_offset.saturating_add(seg.size);
                        if stream.pos == seg.stream_offset && seg_end <= req_start {
                            let seg_key = DecodedEntryKey {
                                fingerprint,
                                entry_index: seg.entry_index,
                            };
                            let should_capture = seg.cacheable
                                && seg.size <= solid_cap
                                && skipped_cached.saturating_add(seg.size) <= solid_cap
                                && !decode_pool.contains(seg_key);
                            if should_capture {
                                let buf = read_vec(&mut stream.reader, seg.size as usize, ctx)
                                    .map_err(map_io_err)?;
                                let got = buf.len() as u64;
                                stream.pos = stream.pos.saturating_add(got);
                                if got == seg.size {
                                    skipped_cached = skipped_cached.saturating_add(got);
                                    decode_pool.insert(seg_key, Bytes::from(buf));
                                } else {
                                    return Ok(out_mode.empty_outcome());
                                }
                                seg_i += 1;
                                continue;
                            }
                        }
                        let next_stop = seg_end.min(req_start);
                        let skip = next_stop.saturating_sub(stream.pos);
                        if skip > 0 {
                            let skipped =
                                skip_exact(&mut stream.reader, skip, &mut skip_scratch, ctx)
                                    .map_err(map_io_err)?;
                            stream.pos = stream.pos.saturating_add(skipped);
                            if skipped < skip {
                                return Ok(out_mode.empty_outcome());
                            }
                        }
                        if stream.pos >= seg_end {
                            seg_i += 1;
                        }
                    } else {
                        let skip = req_start.saturating_sub(stream.pos);
                        let skipped = skip_exact(&mut stream.reader, skip, &mut skip_scratch, ctx)
                            .map_err(map_io_err)?;
                        stream.pos = stream.pos.saturating_add(skipped);
                        if skipped < skip {
                            return Ok(out_mode.empty_outcome());
                        }
                    }
                }
            }
        }

        // Now `stream.pos == req_start`: either materialize small whole entries into `decode_pool`
        // (eliminating repeated solid re-scans for chunked `block_cache` reads and nested archives),
        // or read ONLY the requested target bytes straight into the output target.
        let (got, outcome) = if eager_cache_target {
            let full = Bytes::from(
                read_vec(&mut stream.reader, target.size as usize, ctx).map_err(map_io_err)?,
            );
            let full_len = full.len();
            stream.pos = stream.pos.saturating_add(full_len as u64);
            if full_len as u64 == target.size
                && let Some(key) = target_key
            {
                decode_pool.insert(key, full.clone());
            }
            let copy_n = want.min(full_len);
            let outcome = match out_mode {
                ReadTarget::Slice(dst) => {
                    dst[..copy_n].copy_from_slice(&full[..copy_n]);
                    ReadOutcome::Filled(copy_n)
                }
                ReadTarget::Owned(_) => ReadOutcome::Owned(full.slice(..copy_n)),
            };
            (copy_n, outcome)
        } else {
            let cache_full = target_key.filter(|_| {
                offset == 0 && max_cache_entry > 0 && target.size <= max_cache_entry
            });
            match out_mode {
                ReadTarget::Slice(dst) => {
                    let got = read_exact_window(&mut stream.reader, &mut dst[..want], ctx)
                        .map_err(map_io_err)?;
                    let got_u64 = got as u64;
                    stream.pos = stream.pos.saturating_add(got_u64);
                    if got_u64 == target.size
                        && let Some(key) = cache_full
                    {
                        decode_pool.insert(key, Bytes::copy_from_slice(&dst[..got]));
                    }
                    (got, ReadOutcome::Filled(got))
                }
                ReadTarget::Owned(_) => {
                    let buf = Bytes::from(
                        read_vec(&mut stream.reader, want, ctx).map_err(map_io_err)?,
                    );
                    let got = buf.len();
                    let got_u64 = got as u64;
                    stream.pos = stream.pos.saturating_add(got_u64);
                    if got_u64 == target.size
                        && let Some(key) = cache_full
                    {
                        decode_pool.insert(key, buf.clone());
                    }
                    (got, ReadOutcome::Owned(buf))
                }
            }
        };

        // Park the live stream if more data remains in the block/solid stream; drop at EOF.
        let to_park = (got > 0 && stream.pos < stream_total_len).then_some(stream);
        flight_guard.finish_and_park(to_park);

        Ok(outcome)
    }

    /// Reads `[offset .. offset + dst.len()]` of `segments[target_seg_idx]` directly into `dst`
    /// through the shared live stream identified by `stream_id`. Never holds its internal mutex
    /// while performing blocking `Read`.
    #[allow(clippy::too_many_arguments)]
    pub fn read_entry_into<F, P>(
        &self,
        stream_id: u64,
        segments: &[SolidStreamSegment],
        target_seg_idx: usize,
        offset: u64,
        dst: &mut [u8],
        seek_floor: u64,
        decode_pool: &DecodedEntryCache,
        fingerprint: BlobFingerprint,
        ctx: &IoCtx,
        open_at: F,
        prepare: P,
    ) -> VfsResult<usize>
    where
        F: FnOnce() -> VfsResult<(u64, R)>,
        P: FnOnce(&mut R),
    {
        match self.read_entry_core(
            stream_id,
            segments,
            target_seg_idx,
            offset,
            ReadTarget::Slice(dst),
            seek_floor,
            decode_pool,
            fingerprint,
            ctx,
            open_at,
            prepare,
        )? {
            ReadOutcome::Filled(n) => Ok(n),
            ReadOutcome::Owned(_) => unreachable!(),
        }
    }

    /// Reads `[offset .. offset + len]` of `segments[target_seg_idx]` into an owned [`Bytes`].
    #[allow(clippy::too_many_arguments)]
    pub fn read_entry_window<F, P>(
        &self,
        stream_id: u64,
        segments: &[SolidStreamSegment],
        target_seg_idx: usize,
        offset: u64,
        len: usize,
        seek_floor: u64,
        decode_pool: &DecodedEntryCache,
        fingerprint: BlobFingerprint,
        ctx: &IoCtx,
        open_at: F,
        prepare: P,
    ) -> VfsResult<Bytes>
    where
        F: FnOnce() -> VfsResult<(u64, R)>,
        P: FnOnce(&mut R),
    {
        match self.read_entry_core(
            stream_id,
            segments,
            target_seg_idx,
            offset,
            ReadTarget::Owned(len),
            seek_floor,
            decode_pool,
            fingerprint,
            ctx,
            open_at,
            prepare,
        )? {
            ReadOutcome::Owned(b) => Ok(b),
            ReadOutcome::Filled(_) => unreachable!(),
        }
    }
}

enum ReadTarget<'a> {
    Slice(&'a mut [u8]),
    Owned(usize),
}

impl ReadTarget<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Slice(dst) => dst.len(),
            Self::Owned(len) => *len,
        }
    }

    fn empty_outcome(self) -> ReadOutcome {
        match self {
            Self::Slice(_) => ReadOutcome::Filled(0),
            Self::Owned(_) => ReadOutcome::Owned(Bytes::new()),
        }
    }
}

enum ReadOutcome {
    Filled(usize),
    Owned(Bytes),
}

/// Producer handle paired with [`ChannelStreamReader`], pumping 64 KiB chunks into a bounded
/// channel (at most 1 MiB in flight) and exiting immediately when the consumer stops.
pub struct ChannelStreamWriter {
    tx: SyncSender<io::Result<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    pending: Vec<u8>,
}

impl fmt::Debug for ChannelStreamWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelStreamWriter")
            .field("stopped", &self.is_stopped())
            .field("pending", &self.pending.len())
            .finish()
    }
}

impl ChannelStreamWriter {
    #[inline]
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Returns the shared cooperative cancellation flag that flips to `true` as soon as the
    /// paired [`ChannelStreamReader`] is dropped or disconnects.
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    fn flush_pending(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::take(&mut self.pending);
        if self.tx.send(Ok(chunk)).is_err() {
            self.stop.store(true, Ordering::Release);
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stream closed"));
        }
        Ok(())
    }

    /// Reports a fatal producer error to the consumer if it has not already stopped.
    pub fn send_err(&self, err: io::Error) {
        if !self.is_stopped() {
            let _ = self.tx.send(Err(err));
        }
    }
}

impl Write for ChannelStreamWriter {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        if self.is_stopped() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stream closed"));
        }
        let total = buf.len();
        while !buf.is_empty() {
            if self.pending.is_empty() && buf.len() >= STREAM_CHUNK_BYTES {
                if self.tx.send(Ok(buf[..STREAM_CHUNK_BYTES].to_vec())).is_err() {
                    self.stop.store(true, Ordering::Release);
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stream closed"));
                }
                buf = &buf[STREAM_CHUNK_BYTES..];
                continue;
            }
            let room = STREAM_CHUNK_BYTES - self.pending.len();
            let take = buf.len().min(room);
            self.pending.extend_from_slice(&buf[..take]);
            buf = &buf[take..];
            if self.pending.len() >= STREAM_CHUNK_BYTES {
                self.flush_pending()?;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_pending()
    }
}

impl Drop for ChannelStreamWriter {
    fn drop(&mut self) {
        if !self.is_stopped() && !self.pending.is_empty() {
            let _ = self.flush_pending();
        }
    }
}

/// Pull-based `Read` adapter backed by a bounded `sync_channel` producer thread (used for
/// push-callback decoders such as `sevenz-turbo::BlockDecoder::for_each_entries_direct` and solid RAR).
///
/// Dropping the reader disconnects the channel and signals cooperative cancellation without
/// blocking the caller thread (safe to drop on async executor threads).
pub struct ChannelStreamReader {
    rx: Option<Receiver<io::Result<Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    stream_cancel: CancelToken,
    request_cancel: CancelToken,
    buf: Vec<u8>,
    buf_pos: usize,
    eof: bool,
}

impl fmt::Debug for ChannelStreamReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelStreamReader")
            .field("eof", &self.eof)
            .field("buffered", &(self.buf.len().saturating_sub(self.buf_pos)))
            .finish()
    }
}

impl ChannelStreamReader {
    /// Spawns a producer thread feeding this reader; receives `(writer, stream_cancel)` so the
    /// producer can wire `stream_cancel` into upstream `BlobPlanReadSeek` reads.
    pub fn spawn<F>(thread_name: &str, request_cancel: CancelToken, producer: F) -> io::Result<Self>
    where
        F: FnOnce(ChannelStreamWriter, CancelToken) + Send + 'static,
    {
        let (tx, rx) = mpsc::sync_channel(STREAM_CHANNEL_SLOTS);
        let stop = Arc::new(AtomicBool::new(false));
        let stream_cancel = CancelToken::new();
        let writer = ChannelStreamWriter {
            tx,
            stop: Arc::clone(&stop),
            pending: Vec::new(),
        };
        let prod_cancel = stream_cancel.clone();
        std::thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || producer(writer, prod_cancel))?;
        Ok(Self {
            rx: Some(rx),
            stop,
            stream_cancel,
            request_cancel,
            buf: Vec::new(),
            buf_pos: 0,
            eof: false,
        })
    }

    #[inline]
    pub fn set_request_cancel(&mut self, cancel: CancelToken) {
        self.request_cancel = cancel;
    }
}

impl Drop for ChannelStreamReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.stream_cancel.cancel();
        // Disconnect channel first so any blocked `tx.send()` wakes immediately.
        self.rx.take();
    }
}

impl Read for ChannelStreamReader {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        loop {
            if self.buf_pos < self.buf.len() {
                let avail = self.buf.len() - self.buf_pos;
                let n = dst.len().min(avail);
                dst[..n].copy_from_slice(&self.buf[self.buf_pos..self.buf_pos + n]);
                self.buf_pos += n;
                if self.buf_pos == self.buf.len() {
                    self.buf.clear();
                    self.buf_pos = 0;
                }
                return Ok(n);
            }
            if self.eof {
                return Ok(0);
            }
            if self.request_cancel.is_cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let Some(ref rx) = self.rx else {
                self.eof = true;
                return Ok(0);
            };
            match rx.recv_timeout(STREAM_RECV_POLL_INTERVAL) {
                Ok(Ok(chunk)) => {
                    if !chunk.is_empty() {
                        self.buf = chunk;
                        self.buf_pos = 0;
                    }
                }
                Ok(Err(e)) => {
                    self.eof = true;
                    return Err(e);
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    self.eof = true;
                    return Ok(0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Barrier;

    use anymount_core::NodeKey;

    use super::*;

    struct SlowCursor {
        inner: Cursor<Vec<u8>>,
        delay: Duration,
    }

    impl Read for SlowCursor {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            self.inner.read(buf)
        }
    }

    fn test_fp() -> BlobFingerprint {
        BlobFingerprint {
            key: NodeKey::ROOT_SEED.derive(42),
            size: Some(1024 * 1024),
            modified: None,
            changed: None,
            transform_hash: 0,
        }
    }

    fn run_concurrent_chunk_burst(
        pool: Arc<SolidStreamPool<SlowCursor>>,
        read_delay: Duration,
        stagger: fn(usize) -> Option<Duration>,
    ) {
        let data: Vec<u8> = (0usize..(512 * 1024))
            .map(|i| (i.wrapping_mul(31) & 0xFF) as u8)
            .collect();
        let segs = vec![SolidStreamSegment {
            entry_index: 0,
            stream_offset: 0,
            size: data.len() as u64,
            cacheable: false,
        }];
        let decode_pool = DecodedEntryCache::new(0);
        let fp = test_fp();
        let start_barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for chunk_idx in 0..8usize {
            let pool = Arc::clone(&pool);
            let segs = segs.clone();
            let decode_pool = Arc::clone(&decode_pool);
            let data_clone = data.clone();
            let barrier = Arc::clone(&start_barrier);
            handles.push(std::thread::spawn(move || {
                let off = (chunk_idx * 64 * 1024) as u64;
                barrier.wait();
                if let Some(wait) = stagger(chunk_idx) {
                    std::thread::sleep(wait);
                }
                let mut dst = vec![0u8; 64 * 1024];
                let got = pool
                    .read_entry_into(
                        0,
                        &segs,
                        0,
                        off,
                        &mut dst,
                        0,
                        &decode_pool,
                        fp,
                        &IoCtx::default(),
                        || {
                            Ok((
                                0,
                                SlowCursor {
                                    inner: Cursor::new(data_clone.clone()),
                                    delay: read_delay,
                                },
                            ))
                        },
                        |_| {},
                    )
                    .unwrap();
                assert_eq!(got, 64 * 1024);
                assert_eq!(dst, &data_clone[off as usize..off as usize + 64 * 1024]);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn solid_stream_pool_hands_off_cursor_across_concurrent_pipelined_chunks() {
        let pool: Arc<SolidStreamPool<SlowCursor>> = Arc::new(SolidStreamPool::new(4));
        run_concurrent_chunk_burst(Arc::clone(&pool), Duration::from_millis(12), |i| {
            (i > 0).then_some(Duration::from_millis(5))
        });
        assert_eq!(
            pool.opens(),
            1,
            "all 8 concurrent pipelined chunks should reuse 1 single live stream, got {} opens",
            pool.opens()
        );
    }

    #[test]
    fn solid_stream_pool_preserves_high_cursor_across_unrelated_backward_read() {
        let data: Vec<u8> = (0..(256 * 1024)).map(|i| (i & 0xFF) as u8).collect();
        let segs = vec![
            SolidStreamSegment {
                entry_index: 0,
                stream_offset: 0,
                size: 64 * 1024,
                cacheable: false,
            },
            SolidStreamSegment {
                entry_index: 1,
                stream_offset: 64 * 1024,
                size: 192 * 1024,
                cacheable: false,
            },
        ];
        let pool: SolidStreamPool<Cursor<Vec<u8>>> = SolidStreamPool::new(4);
        let decode_pool = DecodedEntryCache::new(0);
        let fp = test_fp();
        let ctx = IoCtx::default();

        // Advance primary cursor to 128 KiB (offset 64 KiB inside seg 1).
        let mut buf = vec![0u8; 64 * 1024];
        pool.read_entry_into(
            0,
            &segs,
            1,
            0,
            &mut buf,
            0,
            &decode_pool,
            fp,
            &ctx,
            || Ok((0, Cursor::new(data.clone()))),
            |_| {},
        )
        .unwrap();
        assert_eq!(pool.opens(), 1);

        // Stray backward read on seg 0 (offset 0) opens a second cursor without killing the 128 KiB cursor.
        pool.read_entry_into(
            0,
            &segs,
            0,
            0,
            &mut buf[..4096],
            0,
            &decode_pool,
            fp,
            &ctx,
            || Ok((0, Cursor::new(data.clone()))),
            |_| {},
        )
        .unwrap();
        assert_eq!(pool.opens(), 2);

        // Primary sequential copy resumes at offset 64 KiB of seg 1 (stream pos 128 KiB) -> MUST reuse cursor 1!
        pool.read_entry_into(
            0,
            &segs,
            1,
            64 * 1024,
            &mut buf,
            0,
            &decode_pool,
            fp,
            &ctx,
            || Ok((0, Cursor::new(data.clone()))),
            |_| {},
        )
        .unwrap();
        assert_eq!(buf, &data[128 * 1024..192 * 1024]);
        assert_eq!(
            pool.opens(),
            2,
            "high-offset cursor must survive unrelated backward read"
        );
    }

    #[test]
    fn solid_stream_pool_coalesces_out_of_order_overlapped_reads() {
        let pool: Arc<SolidStreamPool<SlowCursor>> =
            Arc::new(SolidStreamPool::with_order_grace(4, Duration::from_millis(20)));
        run_concurrent_chunk_burst(Arc::clone(&pool), Duration::from_millis(6), |i| {
            (i == 0).then_some(Duration::from_millis(3))
        });
        assert_eq!(
            pool.opens(),
            1,
            "out-of-order overlapped burst should still open only 1 stream, got {}",
            pool.opens()
        );
    }

    #[test]
    fn solid_stream_pool_eager_caches_small_entry_for_concurrent_second_chunk() {
        let data: Vec<u8> = (0usize..(512 * 1024))
            .map(|i| (i.wrapping_mul(13) & 0xFF) as u8)
            .collect();
        let segs = vec![SolidStreamSegment {
            entry_index: 7,
            stream_offset: 0,
            size: data.len() as u64,
            cacheable: true,
        }];
        let pool: Arc<SolidStreamPool<SlowCursor>> = Arc::new(SolidStreamPool::new(4));
        let decode_pool = DecodedEntryCache::new(16 * 1024 * 1024);
        let fp = test_fp();

        let barrier = Arc::new(Barrier::new(2));
        let p0 = Arc::clone(&pool);
        let s0 = segs.clone();
        let dp0 = Arc::clone(&decode_pool);
        let d0 = data.clone();
        let b0 = Arc::clone(&barrier);
        let h0 = std::thread::spawn(move || {
            b0.wait();
            let mut dst = vec![0u8; 256 * 1024];
            let got = p0
                .read_entry_into(
                    0,
                    &s0,
                    0,
                    0,
                    &mut dst,
                    0,
                    &dp0,
                    fp,
                    &IoCtx::default(),
                    || {
                        Ok((
                            0,
                            SlowCursor {
                                inner: Cursor::new(d0.clone()),
                                delay: Duration::from_millis(8),
                            },
                        ))
                    },
                    |_| {},
                )
                .unwrap();
            assert_eq!(got, 256 * 1024);
            assert_eq!(dst, &d0[..256 * 1024]);
        });

        let p1 = Arc::clone(&pool);
        let s1 = segs.clone();
        let dp1 = Arc::clone(&decode_pool);
        let d1 = data.clone();
        let b1 = Arc::clone(&barrier);
        let h1 = std::thread::spawn(move || {
            b1.wait();
            let mut dst = vec![0u8; 256 * 1024];
            let got = p1
                .read_entry_into(
                    0,
                    &s1,
                    0,
                    256 * 1024,
                    &mut dst,
                    0,
                    &dp1,
                    fp,
                    &IoCtx::default(),
                    || {
                        Ok((
                            0,
                            SlowCursor {
                                inner: Cursor::new(d1.clone()),
                                delay: Duration::from_millis(8),
                            },
                        ))
                    },
                    |_| {},
                )
                .unwrap();
            assert_eq!(got, 256 * 1024);
            assert_eq!(dst, &d1[256 * 1024..]);
        });

        h0.join().unwrap();
        h1.join().unwrap();
        assert_eq!(pool.opens(), 1);
        assert!(decode_pool.contains(DecodedEntryKey {
            fingerprint: fp,
            entry_index: 7,
        }));
    }

    #[test]
    fn solid_stream_pool_uses_seek_floor_without_destroying_low_cursor() {
        let data: Vec<u8> = (0usize..(512 * 1024))
            .map(|i| (i.wrapping_mul(41) & 0xFF) as u8)
            .collect();
        let segs = vec![
            SolidStreamSegment {
                entry_index: 0,
                stream_offset: 0,
                size: 128 * 1024,
                cacheable: false,
            },
            SolidStreamSegment {
                entry_index: 1,
                stream_offset: 128 * 1024,
                size: 256 * 1024,
                cacheable: false,
            },
            SolidStreamSegment {
                entry_index: 2,
                stream_offset: 384 * 1024,
                size: 128 * 1024,
                cacheable: false,
            },
        ];
        let pool: SolidStreamPool<Cursor<Vec<u8>>> =
            SolidStreamPool::with_order_grace(4, Duration::ZERO);
        let decode_pool = DecodedEntryCache::new(0);
        let fp = test_fp();
        let ctx = IoCtx::default();

        // 1. Sequential read at offset 0..64 KiB leaves low cursor parked at 64 KiB.
        let mut buf = vec![0u8; 64 * 1024];
        pool.read_entry_into(
            0,
            &segs,
            0,
            0,
            &mut buf,
            0,
            &decode_pool,
            fp,
            &ctx,
            || Ok((0, Cursor::new(data.clone()))),
            |_| {},
        )
        .unwrap();
        assert_eq!(buf, &data[..64 * 1024]);
        assert_eq!(pool.opens(), 1);
        assert_eq!(decode_pool.seek_hits(), 0);

        // 2. Long forward jump to seg 2 (384 KiB) with `seek_floor = 256 KiB` skips the 64 KiB
        // cursor and jumps straight to 256 KiB, recording a seek checkpoint hit and preserving
        // the 64 KiB cursor in `idle`.
        pool.read_entry_into(
            0,
            &segs,
            2,
            0,
            &mut buf,
            256 * 1024,
            &decode_pool,
            fp,
            &ctx,
            || Ok((256 * 1024, Cursor::new(data[256 * 1024..].to_vec()))),
            |_| {},
        )
        .unwrap();
        assert_eq!(buf, &data[384 * 1024..448 * 1024]);
        assert_eq!(pool.opens(), 2);
        assert_eq!(decode_pool.seek_hits(), 1);

        // 3. Low sequential read resumes at 64 KiB..128 KiB -> MUST reuse cursor 1 with 0 opens!
        pool.read_entry_into(
            0,
            &segs,
            0,
            64 * 1024,
            &mut buf,
            0,
            &decode_pool,
            fp,
            &ctx,
            || Ok((0, Cursor::new(data.clone()))),
            |_| {},
        )
        .unwrap();
        assert_eq!(buf, &data[64 * 1024..128 * 1024]);
        assert_eq!(pool.opens(), 2);
    }

    #[test]
    fn solid_stream_pool_captures_tail_predecessors_for_reverse_scans() {
        const SEG_SIZE: usize = 16 * 1024;
        const SEG_COUNT: usize = 20;
        let data: Vec<u8> = (0usize..(SEG_SIZE * SEG_COUNT))
            .map(|i| ((i.wrapping_mul(53) ^ (i >> 6)) & 0xFF) as u8)
            .collect();
        let segs: Vec<SolidStreamSegment> = (0..SEG_COUNT)
            .map(|i| SolidStreamSegment {
                entry_index: i,
                stream_offset: (i * SEG_SIZE) as u64,
                size: SEG_SIZE as u64,
                cacheable: true,
            })
            .collect();

        // Budget = 128 KiB -> `solid_prefetch_cap` = 64 KiB = exactly 4 predecessor segments.
        let pool: SolidStreamPool<Cursor<Vec<u8>>> =
            SolidStreamPool::with_order_grace(4, Duration::ZERO);
        let decode_pool = DecodedEntryCache::new(128 * 1024);
        let fp = test_fp();
        let ctx = IoCtx::default();

        let read_seg = |seg_idx: usize| -> Vec<u8> {
            let key = DecodedEntryKey {
                fingerprint: fp,
                entry_index: seg_idx,
            };
            if let Some(cached) = decode_pool.get(key) {
                return cached.to_vec();
            }
            let out = pool
                .read_entry_window(
                    0,
                    &segs,
                    seg_idx,
                    0,
                    SEG_SIZE,
                    0,
                    &decode_pool,
                    fp,
                    &ctx,
                    || Ok((0, Cursor::new(data.clone()))),
                    |_| {},
                )
                .unwrap();
            out.to_vec()
        };

        // 1. Reading the last segment (19) skips 0..18 and must capture the TAIL 4 (15..=18),
        //    leaving distant segments 0..=14 uncached.
        assert_eq!(read_seg(19), &data[19 * SEG_SIZE..20 * SEG_SIZE]);
        assert_eq!(pool.opens(), 1);
        for distant in 0..15 {
            assert!(
                !decode_pool.contains(DecodedEntryKey {
                    fingerprint: fp,
                    entry_index: distant,
                }),
                "distant segment {distant} should not pollute decode cache"
            );
        }

        // 2. Reverse scan 18 -> 17 -> 16 -> 15 hits the tail-captured cache with ZERO re-opens!
        for idx in (15..=18).rev() {
            assert_eq!(read_seg(idx), &data[idx * SEG_SIZE..(idx + 1) * SEG_SIZE]);
        }
        assert_eq!(pool.opens(), 1);

        // 3. Stepping past the tail window to segment 14 opens stream #2 and captures 10..=13.
        assert_eq!(read_seg(14), &data[14 * SEG_SIZE..15 * SEG_SIZE]);
        assert_eq!(pool.opens(), 2);
        for idx in (10..=13).rev() {
            assert_eq!(read_seg(idx), &data[idx * SEG_SIZE..(idx + 1) * SEG_SIZE]);
        }
        assert_eq!(pool.opens(), 2);
    }
}
