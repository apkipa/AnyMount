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
use std::time::Duration;

use anymount_core::{
    BlobExecutor, BlobFingerprint, BlobPlan, Bytes, CancelToken, IoCtx, ReadIntoOut, VfsError,
    VfsErrorKind, VfsResult,
};
use parking_lot::Mutex;

use crate::READ_AHEAD_BYTES;
use crate::cache::{DecodedEntryCache, DecodedEntryKey};

const STREAM_CHANNEL_SLOTS: usize = 4;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_RECV_POLL_INTERVAL: Duration = Duration::from_millis(25);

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

    fn map_err(e: VfsError) -> io::Error {
        if e.kind() == VfsErrorKind::Cancelled {
            io::Error::new(io::ErrorKind::Interrupted, e.to_string())
        } else {
            io::Error::other(e.to_string())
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
            let n = match BlobExecutor::read_into(&self.plan, &self.ctx, self.pos, &mut buf[..want])
                .map_err(Self::map_err)?
            {
                ReadIntoOut::Filled(n) => n,
                ReadIntoOut::Pending(fut) => {
                    let data = futures_lite::future::block_on(fut).map_err(Self::map_err)?;
                    let n = data.len().min(want);
                    buf[..n].copy_from_slice(&data[..n]);
                    n
                }
            };
            self.pos += n as u64;
            return Ok(n);
        }

        let fetch = avail.min(READ_AHEAD_BYTES as u64) as usize;
        let data = futures_lite::future::block_on(BlobExecutor::read_owned(
            &self.plan, &self.ctx, self.pos, fetch,
        ))
        .map_err(Self::map_err)?;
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

/// Skips `offset` bytes from a sequential `Read` stream and reads up to `want` bytes,
/// checking cancellation cooperatively on every chunk.
pub fn stream_read_window(
    reader: &mut dyn Read,
    offset: u64,
    want: usize,
    ctx: &IoCtx,
) -> io::Result<Vec<u8>> {
    if offset > 0 && skip_exact(reader, offset, ctx)? < offset {
        return Ok(Vec::new());
    }
    let mut out = vec![0u8; want];
    let mut filled = 0;
    while filled < want {
        if ctx.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = reader.read(&mut out[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    out.truncate(filled);
    Ok(out)
}

fn skip_exact(reader: &mut dyn Read, mut skip_rem: u64, ctx: &IoCtx) -> io::Result<u64> {
    let mut skipped = 0u64;
    let mut scratch = [0u8; 16 * 1024];
    while skip_rem > 0 {
        if ctx.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let step = (skip_rem as usize).min(scratch.len());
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

/// Bounded pool of reusable live decompression streams keyed by physical stream ID
/// (`block_index` for 7z; `0` for solid RAR, `member_index` for non-solid RAR).
///
/// Treats every compression block/solid stream as **one continuous byte stream** across both
/// intra-file sequential reads and cross-file solid traversal:
/// - Reuses an active stream parked at `pos <= req_start` (picking the closest one).
/// - Captures skipped small sibling segments into `DecodedEntryCache` as it advances through them
///   (zero extra decompression).
/// - Stops right at `req_end` and parks the live stream there for the next chunk or next file
///   (zero speculative post-target read amplification, O(B) single-pass traversal of huge solid blocks).
/// - Immediately drops streams at stream EOF, on backward seek, on error/cancel, or LRU eviction.
pub struct SolidStreamPool<R> {
    max_streams: usize,
    streams: Mutex<VecDeque<ActiveSolidStream<R>>>,
    opens: AtomicU64,
}

impl<R> fmt::Debug for SolidStreamPool<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let active: Vec<(u64, u64)> = self
            .streams
            .lock()
            .iter()
            .map(|s| (s.stream_id, s.pos))
            .collect();
        f.debug_struct("SolidStreamPool")
            .field("max_streams", &self.max_streams)
            .field("active", &active)
            .field("opens", &self.opens())
            .finish()
    }
}

impl<R> SolidStreamPool<R> {
    pub fn new(max_streams: usize) -> Self {
        Self {
            max_streams: max_streams.max(1),
            streams: Mutex::new(VecDeque::new()),
            opens: AtomicU64::new(0),
        }
    }

    pub fn opens(&self) -> u64 {
        self.opens.load(Ordering::Relaxed)
    }
}

impl<R: Read> SolidStreamPool<R> {
    /// Reads `[offset .. offset + len]` of `segments[target_seg_idx]` through the shared live stream
    /// identified by `stream_id`. Never holds its internal mutex while performing blocking `Read`.
    #[allow(clippy::too_many_arguments)]
    pub fn read_entry_window<F, P>(
        &self,
        stream_id: u64,
        segments: &[SolidStreamSegment],
        target_seg_idx: usize,
        offset: u64,
        len: usize,
        decode_pool: &DecodedEntryCache,
        fingerprint: BlobFingerprint,
        ctx: &IoCtx,
        open_from_zero: F,
        prepare: P,
    ) -> VfsResult<Bytes>
    where
        F: FnOnce() -> VfsResult<R>,
        P: FnOnce(&mut R),
    {
        let target = segments[target_seg_idx];
        if len == 0 || offset >= target.size {
            return Ok(Bytes::new());
        }
        let want = target.size.saturating_sub(offset).min(len as u64) as usize;
        let req_start = target.stream_offset.saturating_add(offset);
        let stream_total_len = segments
            .last()
            .map(|s| s.stream_offset.saturating_add(s.size))
            .unwrap_or(0);

        // Pick the parked stream for `stream_id` with the largest `pos <= req_start`.
        let active = {
            let mut q = self.streams.lock();
            let best_idx = q
                .iter()
                .enumerate()
                .filter(|(_, s)| s.stream_id == stream_id && s.pos <= req_start)
                .max_by_key(|(_, s)| s.pos)
                .map(|(i, _)| i);
            match best_idx {
                Some(i) => q.remove(i),
                None => {
                    // Backward seek on this stream: drop one stale cursor positioned past `req_start`.
                    if let Some(stale) = q
                        .iter()
                        .position(|s| s.stream_id == stream_id && s.pos > req_start)
                    {
                        drop(q.remove(stale));
                    }
                    None
                }
            }
        };

        let mut stream = match active {
            Some(cur) => cur,
            None => {
                self.opens.fetch_add(1, Ordering::Relaxed);
                decode_pool.record_stream_open();
                ActiveSolidStream {
                    stream_id,
                    reader: open_from_zero()?,
                    pos: 0,
                }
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

        // Advance from `stream.pos` to `req_start`, opportunistically capturing skipped small siblings.
        let max_cache_entry = decode_pool.budget_bytes() as u64;
        let solid_cap = decode_pool.solid_prefetch_cap();
        let mut skipped_cached: u64 = 0;

        if stream.pos < req_start {
            let mut seg_i = segments.partition_point(|s| {
                s.stream_offset.saturating_add(s.size) <= stream.pos
            });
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
                            && max_cache_entry > 0
                            && seg.size <= max_cache_entry
                            && skipped_cached.saturating_add(seg.size) <= solid_cap
                            && decode_pool.get(seg_key).is_none();
                        if should_capture {
                            let buf = stream_read_window(
                                &mut stream.reader,
                                0,
                                seg.size as usize,
                                ctx,
                            )
                            .map_err(map_io_err)?;
                            let got = buf.len() as u64;
                            stream.pos = stream.pos.saturating_add(got);
                            if got == seg.size {
                                skipped_cached = skipped_cached.saturating_add(got);
                                decode_pool.insert(seg_key, Bytes::from(buf));
                            } else {
                                return Ok(Bytes::new());
                            }
                            seg_i += 1;
                            continue;
                        }
                        seg_i += 1;
                    }
                    let next_stop = seg_end.min(req_start);
                    let skip = next_stop.saturating_sub(stream.pos);
                    if skip > 0 {
                        let skipped =
                            skip_exact(&mut stream.reader, skip, ctx).map_err(map_io_err)?;
                        stream.pos = stream.pos.saturating_add(skipped);
                        if skipped < skip {
                            return Ok(Bytes::new());
                        }
                    }
                    if stream.pos >= seg_end {
                        seg_i += 1;
                    }
                } else {
                    let skip = req_start.saturating_sub(stream.pos);
                    let skipped = skip_exact(&mut stream.reader, skip, ctx).map_err(map_io_err)?;
                    stream.pos = stream.pos.saturating_add(skipped);
                    if skipped < skip {
                        return Ok(Bytes::new());
                    }
                }
            }
        }

        // Now `stream.pos == req_start`: read ONLY the requested target bytes.
        let data = Bytes::from(
            stream_read_window(&mut stream.reader, 0, want, ctx).map_err(map_io_err)?,
        );
        let got = data.len() as u64;
        stream.pos = stream.pos.saturating_add(got);

        if target.cacheable
            && offset == 0
            && got == target.size
            && max_cache_entry > 0
            && target.size <= max_cache_entry
        {
            let target_key = DecodedEntryKey {
                fingerprint,
                entry_index: target.entry_index,
            };
            decode_pool.insert(target_key, data.clone());
        }

        // Park the live stream if more data remains in the block/solid stream; drop at EOF.
        if got > 0 && stream.pos < stream_total_len {
            let mut q = self.streams.lock();
            while q.len() >= self.max_streams {
                drop(q.pop_front());
            }
            q.push_back(stream);
        }

        Ok(data)
    }
}

/// Producer handle paired with [`ChannelStreamReader`], pumping 64 KiB chunks into a bounded
/// channel (at most 256 KiB in flight) and exiting immediately when the consumer stops.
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

    /// Streams all bytes from `reader` into the bounded channel in 64 KiB chunks until EOF or
    /// consumer stop/disconnect.
    pub fn pump_from(&mut self, reader: &mut dyn Read) -> io::Result<()> {
        if !self.pending.is_empty() {
            let _ = self.flush_pending();
        }
        let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
        loop {
            if self.is_stopped() {
                return Ok(());
            }
            let n = reader.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            if self.tx.send(Ok(buf[..n].to_vec())).is_err() {
                self.stop.store(true, Ordering::Release);
                return Ok(());
            }
        }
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
/// push-callback decoders such as `sevenz-rust2::BlockDecoder::for_each_entries` and solid RAR).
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
