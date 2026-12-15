//! True Sans-I/O streaming DEFLATE / Zlib decompression leaf (`FlateStreamLeaf`) and bounded
//! in-memory decompression helper (`decompress_flate_bytes`).

use std::io::Read;
use std::sync::Arc;

use anymount_core::{AsyncBlobLeaf, BlobExecutor, BlobPlan, IoCtx, MaybeAsync, VfsError, VfsResult};
use flate2::read::{DeflateDecoder, ZlibDecoder};
use flate2::{Decompress, FlushDecompress, Status};
use parking_lot::Mutex;

use crate::READ_AHEAD_BYTES;

/// Compression framing supported by [`FlateStreamLeaf`] and [`decompress_flate_bytes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlateKind {
    RawDeflate,
    Zlib,
}

enum FlateStep {
    Done,
    NeedInput { in_offset: u64, len: usize },
}

/// Pure Sans-I/O streaming DEFLATE / Zlib state machine powered directly by `flate2::Decompress`
/// (zero `std::io::Read`, zero `block_on`, zero `blocking::unblock`, and completely agnostic to
/// whether the upstream `BlobPlan` is sync or async).
struct SansIoFlateState {
    decompress: Decompress,
    in_offset: u64,
    in_buf: Vec<u8>,
    in_pos: usize,
    in_eof: bool,
    out_pos: u64,
    stream_end: bool,
}

impl SansIoFlateState {
    fn new(kind: FlateKind) -> Self {
        Self {
            decompress: Decompress::new(matches!(kind, FlateKind::Zlib)),
            in_offset: 0,
            in_buf: Vec::new(),
            in_pos: 0,
            in_eof: false,
            out_pos: 0,
            stream_end: false,
        }
    }

    fn feed_input(&mut self, chunk: Vec<u8>) {
        if chunk.is_empty() {
            self.in_eof = true;
            return;
        }
        self.in_offset = self.in_offset.saturating_add(chunk.len() as u64);
        if self.in_buf.is_empty() {
            self.in_buf = chunk;
            self.in_pos = 0;
        } else {
            self.in_buf.extend_from_slice(&chunk);
        }
    }

    fn request_more(&mut self, compressed_size: u64) -> Option<FlateStep> {
        let avail = compressed_size.saturating_sub(self.in_offset);
        if avail == 0 {
            self.in_eof = true;
            return None;
        }
        if self.in_pos > 0 {
            self.in_buf.drain(..self.in_pos);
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
    ) -> VfsResult<FlateStep> {
        let mut skip_scratch = [0u8; 8192];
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

            let input = &self.in_buf[self.in_pos..];
            let flush = if self.in_eof && input.is_empty() {
                FlushDecompress::Sync
            } else {
                FlushDecompress::None
            };

            let before_in = self.decompress.total_in();
            let before_out = self.decompress.total_out();

            let status = if self.out_pos < target_offset {
                let skip_step =
                    (target_offset - self.out_pos).min(skip_scratch.len() as u64) as usize;
                self.decompress
                    .decompress(input, &mut skip_scratch[..skip_step], flush)
            } else {
                self.decompress
                    .decompress(input, &mut out[*out_filled..], flush)
            }
            .map_err(|e| VfsError::corrupt_archive(format!("stream inflate error: {e}")))?;

            let consumed = (self.decompress.total_in() - before_in) as usize;
            let produced = self.decompress.total_out() - before_out;
            if self.out_pos >= target_offset {
                *out_filled += produced as usize;
            }
            self.in_pos += consumed;
            self.out_pos += produced;

            if self.in_pos >= self.in_buf.len() {
                self.in_buf.clear();
                self.in_pos = 0;
            }

            match status {
                Status::StreamEnd => {
                    self.stream_end = true;
                    return Ok(FlateStep::Done);
                }
                Status::Ok => {}
                Status::BufError if consumed == 0 && produced == 0 => {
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

/// True Sans-I/O streaming DEFLATE / Zlib [`AsyncBlobLeaf`]:
/// - Drives `flate2::Decompress` directly against `BlobExecutor::read_owned` (`MaybeAsync`):
///   zero `blocking::unblock`, zero `block_on`, zero sync/async inspection of upstream.
/// - Sync upstreams run completely inline (`MaybeAsync::Ready`, 0 `Box::pin`); async upstreams
///   suspend natively on `.await` with zero blocked worker threads.
/// - Retains the active `Decompress` state across sequential `read_at` calls (`O(N)` streaming
///   with only 64 KiB compressed input buffer + 32 KiB sliding window).
///
/// TODO(v0.2/stream_transform): Promote `SansIoFlateState` to a core Sans-I/O `StreamTransform`
/// driven directly by `BlobExecutor` (shared with Zstd/BZip2/LZ4 `decompress` operators) so
/// sync `read_into` inflates straight into caller `dst: &mut [u8]` with zero output `Vec` copy;
/// also add incremental 32 KiB sliding-window Checkpoint snapshots (`inflateCopy` / seek_bridge)
/// for O(1) backward random seek on huge Deflate streams. Once Rust stabilizes resumable
/// coroutines, complex multi-step Sans-I/O parsers can also replace hand-written state enums.
#[derive(Clone)]
pub struct FlateStreamLeaf {
    compressed_plan: BlobPlan,
    compressed_size: u64,
    kind: FlateKind,
    uncompressed_size: u64,
    live_state: Arc<Mutex<Option<SansIoFlateState>>>,
}

impl std::fmt::Debug for FlateStreamLeaf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pos = self.live_state.lock().as_ref().map(|s| s.out_pos);
        f.debug_struct("FlateStreamLeaf")
            .field("kind", &self.kind)
            .field("compressed_size", &self.compressed_size)
            .field("uncompressed_size", &self.uncompressed_size)
            .field("active_pos", &pos)
            .finish()
    }
}

impl FlateStreamLeaf {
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
        }
    }

    fn park_if_live(&self, state: SansIoFlateState) {
        if !state.stream_end && state.out_pos < self.uncompressed_size {
            let mut g = self.live_state.lock();
            if g.is_none() {
                *g = Some(state);
            }
        }
    }
}

impl AsyncBlobLeaf for FlateStreamLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 || offset >= self.uncompressed_size || self.compressed_size == 0 {
            return MaybeAsync::ready(Ok(Vec::new()));
        }
        let want = self
            .uncompressed_size
            .saturating_sub(offset)
            .min(len as u64) as usize;

        let mut state = match self.live_state.lock().take() {
            Some(s) if s.out_pos <= offset => s,
            _ => SansIoFlateState::new(self.kind),
        };
        let mut out = vec![0u8; want];
        let mut out_filled = 0usize;

        loop {
            if let Err(e) = ctx.cancel.check() {
                return MaybeAsync::ready(Err(e));
            }
            match state.step(self.compressed_size, offset, &mut out, &mut out_filled) {
                Ok(FlateStep::Done) => {
                    out.truncate(out_filled);
                    self.park_if_live(state);
                    return MaybeAsync::ready(Ok(out));
                }
                Ok(FlateStep::NeedInput { in_offset, len }) => {
                    match BlobExecutor::read_owned(&self.compressed_plan, ctx, in_offset, len)
                        .try_into_ready()
                    {
                        Ok(Ok(chunk)) => state.feed_input(chunk),
                        Ok(Err(e)) => return MaybeAsync::ready(Err(e)),
                        Err(first_fut) => {
                            let leaf = self.clone();
                            let ctx = ctx.clone();
                            return MaybeAsync::pending(async move {
                                state.feed_input(first_fut.await?);
                                loop {
                                    ctx.cancel.check()?;
                                    match state.step(
                                        leaf.compressed_size,
                                        offset,
                                        &mut out,
                                        &mut out_filled,
                                    )? {
                                        FlateStep::Done => {
                                            out.truncate(out_filled);
                                            leaf.park_if_live(state);
                                            return Ok(out);
                                        }
                                        FlateStep::NeedInput { in_offset, len } => {
                                            let chunk = BlobExecutor::read_owned(
                                                &leaf.compressed_plan,
                                                &ctx,
                                                in_offset,
                                                len,
                                            )
                                            .await?;
                                            state.feed_input(chunk);
                                        }
                                    }
                                }
                            });
                        }
                    }
                }
                Err(e) => return MaybeAsync::ready(Err(e)),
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
    fn read_limited<R: Read>(reader: R, max_bytes: usize, label: &str) -> VfsResult<Vec<u8>> {
        let mut out = Vec::new();
        reader
            .take((max_bytes + 1) as u64)
            .read_to_end(&mut out)
            .map_err(|e| VfsError::corrupt_archive(format!("{label} failed: {e}")))?;
        if out.len() > max_bytes {
            return Err(VfsError::corrupt_archive(format!(
                "{label} exceeded {max_bytes} byte safety limit"
            )));
        }
        Ok(out)
    }
    match kind {
        FlateKind::RawDeflate => {
            read_limited(DeflateDecoder::new(compressed), max_bytes, "inflate_bytes")
        }
        FlateKind::Zlib => read_limited(ZlibDecoder::new(compressed), max_bytes, "zlib_bytes"),
    }
}
