//! High-speed 7z [`ArchiveFormat`] driver powered by `sevenz-turbo` (`Apache-2.0`, `lzma-turbo`
//! assembly decode loops + pure-Rust `native-crypto` & `bzip2-permissive`), supporting
//! LZMA/LZMA2/BZip2/Deflate/PPMd/LZ4/Zstd/BCJ/Delta/AES-256, zero-copy `subrange` for unencrypted
//! single-stream `COPY` blocks, and adaptive solid-block caching via the shared [`DecodedEntryCache`].

use std::fmt;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use anymount_archive::{
    ArchiveEntryMeta, ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveRegistry, ArchiveToc,
    ArchiveTree, ArchiveTreeBuilder, BlobPlanReadSeek, ChannelStreamReader, DecodedEntryCache,
    DecodedEntryKey, DuplicateEntryPolicy, PasswordList, PasswordProbeCache, SolidStreamPool,
    SolidStreamSegment, probe_password_pool, read_plan_blocking, slice_bytes,
};
use anymount_core::{
    BlobFingerprint, BlobPlan, BlobReader, Bytes, IoCtx, LogicalRange, MaybeAsync, NodeKey,
    ReadIntoOut, Timestamp, Timestamps, VfsError, VfsErrorKind, VfsResult,
};
use parking_lot::Mutex;
use sevenz_turbo::{
    Archive, ArchiveLimits, BlockDecoder, EncoderMethod, NtTime, Password, PositionalLzma2Folder,
    PositionalLzma2Run, ReadAt, SIGNATURE_HEADER_SIZE,
};

const SEVENZ_MAGIC: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
const MAX_LIVE_BLOCK_STREAMS: usize = 8;
/// Minimum uncompressed block size eligible for lazy LZMA2 Reset-Chunk seek indexing.
const MIN_LZMA2_SEEK_BLOCK_BYTES: u64 = 512 * 1024;
/// Minimum stream offset before triggering a lazy Reset-Chunk scan (avoids scanning tiny jumps).
const MIN_LZMA2_SEEK_SCAN_OFFSET: u64 = 256 * 1024;
/// Skip jumping to a new Reset-Chunk when a hot cursor is already within this gap behind `req_start`.
const MAX_CONTIGUOUS_CURSOR_GAP: u64 = 1024 * 1024;
/// Upper bound on packed block size scanned synchronously for LZMA2 Reset-Chunk framing headers.
const MAX_LZMA2_SCAN_PACKED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const LZMA2_SCAN_BUF_BYTES: usize = 512 * 1024;
/// Structural 7z header ceiling for multi-million-file archives.
const SEVENZ_MAX_ENTRIES: u64 = 16_000_000;
const SEVENZ_MIN_HEADER_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

fn build_sevenz_limits(memory_limit_bytes: u64) -> ArchiveLimits {
    let mut limits = ArchiveLimits::memory(memory_limit_bytes);
    let header_cap = memory_limit_bytes.max(SEVENZ_MIN_HEADER_BUDGET_BYTES);
    limits.max_entries = SEVENZ_MAX_ENTRIES;
    limits.max_total_coders = SEVENZ_MAX_ENTRIES;
    limits.max_header_unpacked_bytes = header_cap;
    limits.max_total_name_bytes = header_cap;
    limits
}

/// Stateless positional [`ReadAt`] adapter over any random-access [`BlobPlan`] for
/// [`PositionalLzma2Folder`] Reset-Chunk scanning and decoding.
struct BlobPlanReadAt {
    plan: BlobPlan,
    size: u64,
}

impl ReadAt for BlobPlanReadAt {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if buf.is_empty() || offset >= self.size {
            return Ok(0);
        }
        let want = (self.size - offset).min(buf.len() as u64) as usize;
        read_plan_blocking(&self.plan, &IoCtx::default(), offset, &mut buf[..want])
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.size)
    }
}

type Lzma2SeekTarget = (Arc<[PositionalLzma2Run]>, usize);

enum LazyLzma2Runs {
    Unscanned,
    Unavailable,
    Ready(Arc<[PositionalLzma2Run]>),
}

struct PositionalBlockIndex {
    folder: PositionalLzma2Folder,
    source: Arc<dyn ReadAt>,
    runs: Mutex<LazyLzma2Runs>,
}

impl PositionalBlockIndex {
    fn get_or_scan(&self, ctx: &IoCtx) -> VfsResult<Option<Arc<[PositionalLzma2Run]>>> {
        let mut guard = self.runs.lock();
        match &*guard {
            LazyLzma2Runs::Ready(runs) => return Ok(Some(Arc::clone(runs))),
            LazyLzma2Runs::Unavailable => return Ok(None),
            LazyLzma2Runs::Unscanned => {}
        }

        let packed = self.folder.packed_range();
        let buf_len = (packed.size as usize).clamp(1, LZMA2_SCAN_BUF_BYTES);
        let mut buf = vec![0u8; buf_len];
        let mut scanner = self.folder.scanner();
        let mut runs = Vec::new();
        let mut off = 0u64;

        while off < packed.size {
            ctx.cancel.check()?;
            let want = (packed.size - off).min(buf.len() as u64) as usize;
            let n = self
                .source
                .read_at(&mut buf[..want], packed.offset + off)
                .map_err(|e| VfsError::corrupt_archive(format!("7z LZMA2 scan read failed: {e}")))?;
            if n == 0 {
                *guard = LazyLzma2Runs::Unavailable;
                return Ok(None);
            }
            let mut pos = 0usize;
            while pos < n {
                let used = match scanner.feed(&buf[pos..n]) {
                    Ok(u) => u,
                    Err(_) => {
                        *guard = LazyLzma2Runs::Unavailable;
                        return Ok(None);
                    }
                };
                pos += used;
                while let Some(run) = scanner.next_run() {
                    runs.push(run);
                }
                if used == 0 {
                    *guard = LazyLzma2Runs::Unavailable;
                    return Ok(None);
                }
            }
            off += n as u64;
        }
        if scanner.finish().is_err() || runs.len() < 2 {
            *guard = LazyLzma2Runs::Unavailable;
            return Ok(None);
        }
        let arc: Arc<[PositionalLzma2Run]> = Arc::from(runs);
        *guard = LazyLzma2Runs::Ready(Arc::clone(&arc));
        Ok(Some(arc))
    }
}

#[derive(Debug, Clone)]
struct SevenzEntryRecord {
    file_index: usize,
    size: u64,
    has_stream: bool,
    block_index: Option<usize>,
    segment_index: Option<usize>,
    /// Populated when the entry lives alone in a single unencrypted `COPY` block for zero-copy `subrange`.
    copy_data_offset: Option<u64>,
}

struct SevenzToc {
    fingerprint: BlobFingerprint,
    archive: Arc<Archive>,
    tree: ArchiveTree,
    records: Vec<SevenzEntryRecord>,
    /// Per-block continuous stream layout (`block_index -> ordered segments`).
    block_segments: Vec<Vec<SolidStreamSegment>>,
    /// Per-block optional lazy LZMA2 Reset-Chunk jump table (populated for unfiltered pure-LZMA2
    /// blocks >= 512 KiB; zero dictionary bytes retained per run).
    positional_blocks: Vec<Option<PositionalBlockIndex>>,
    /// Block-level live decompression streams keyed by `block_index` (shared across entries in
    /// the same solid block so sequential traversal decodes the block in a single O(B) pass).
    block_streams: SolidStreamPool<ChannelStreamReader>,
    passwords: PasswordList,
    password_cache: Arc<PasswordProbeCache>,
    /// Cached data-phase password resolution (`None` = not yet probed, `Some(Some(pw))` = winner,
    /// `Some(None)` = exhausted). Pre-populated when header encryption already resolved a password.
    resolved_password: Mutex<Option<Option<Arc<str>>>>,
    memory_limit_bytes: u64,
    decode_pool: Arc<DecodedEntryCache>,
    approx_bytes: usize,
}

impl SevenzToc {
    fn is_block_encrypted(&self, block_index: usize) -> bool {
        self.archive.blocks.get(block_index).is_some_and(|block| {
            block
                .coders
                .iter()
                .any(|c| c.encoder_method_id() == EncoderMethod::ID_AES256_SHA256)
        })
    }

    fn resolve_block_password(
        &self,
        archive_plan: &BlobPlan,
        archive_size: u64,
        block_index: usize,
        ctx: &IoCtx,
    ) -> VfsResult<Option<Arc<str>>> {
        if !self.is_block_encrypted(block_index) {
            return Ok(None);
        }
        let mut guard = self.resolved_password.lock();
        if let Some(ref resolved) = *guard {
            return match resolved {
                Some(pw) => Ok(Some(Arc::clone(pw))),
                None => Err(VfsError::new(
                    VfsErrorKind::PermissionDenied,
                    "no matching password in configured password pool (cached)",
                )),
            };
        }
        let (_, matched) = probe_password_pool(
            self.fingerprint,
            &self.passwords,
            &self.password_cache,
            ctx,
            false,
            |cand| {
                verify_7z_block_password(
                    archive_plan,
                    archive_size,
                    &self.archive,
                    block_index,
                    self.memory_limit_bytes,
                    cand,
                    ctx,
                )
            },
        )
        .inspect_err(|e| {
            if e.kind() == VfsErrorKind::PermissionDenied {
                *guard = Some(None);
            }
        })?;
        *guard = Some(matched.clone());
        Ok(matched)
    }

    /// Resolves an independently seekable LZMA2 Reset-Chunk `(runs, start_idx)` for `req_start`
    /// when jumping saves work over continuing an existing near cursor.
    fn resolve_lzma2_seek(
        &self,
        block_index: usize,
        req_start: u64,
        ctx: &IoCtx,
    ) -> VfsResult<Option<Lzma2SeekTarget>> {
        if req_start < MIN_LZMA2_SEEK_SCAN_OFFSET {
            return Ok(None);
        }
        let Some(Some(pbi)) = self.positional_blocks.get(block_index) else {
            return Ok(None);
        };
        if self.block_streams.has_near_cursor(
            block_index as u64,
            req_start,
            MAX_CONTIGUOUS_CURSOR_GAP,
        ) {
            return Ok(None);
        }
        let Some(runs) = pbi.get_or_scan(ctx)? else {
            return Ok(None);
        };
        let idx = runs
            .partition_point(|r| r.output_offset() <= req_start)
            .saturating_sub(1);
        if runs[idx].output_offset() > 0 {
            Ok(Some((runs, idx)))
        } else {
            Ok(None)
        }
    }
}

impl fmt::Debug for SevenzToc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SevenzToc")
            .field("fingerprint", &self.fingerprint)
            .field("entries", &self.tree.entry_count())
            .field("is_solid", &self.archive.is_solid)
            .field("block_streams", &self.block_streams)
            .field("approx_bytes", &self.approx_bytes)
            .finish()
    }
}

impl ArchiveToc for SevenzToc {
    fn tree(&self) -> &ArchiveTree {
        &self.tree
    }

    fn approx_bytes(&self) -> usize {
        self.approx_bytes
    }

    fn open_entry(
        self: Arc<Self>,
        entry: &ArchiveEntryMeta,
        archive_plan: BlobPlan,
        archive_size: u64,
        _ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<BlobPlan>> {
        let Some(rec) = self.records.get(entry.entry_id).cloned() else {
            return MaybeAsync::ready(Err(VfsError::not_found(format!(
                "7z record missing for {}",
                entry.path
            ))));
        };

        if !rec.has_stream || rec.size == 0 {
            return MaybeAsync::ready(Ok(BlobPlan::from_memory(Bytes::new())));
        }

        if let Some(copy_offset) = rec.copy_data_offset {
            return MaybeAsync::ready(
                archive_plan.subrange(LogicalRange::exact(copy_offset, rec.size)),
            );
        }

        let (Some(block_index), Some(segment_index)) = (rec.block_index, rec.segment_index) else {
            return MaybeAsync::ready(Err(VfsError::corrupt_archive(format!(
                "7z entry {} has stream but no block mapping",
                entry.path
            ))));
        };

        let reader = Arc::new(SevenzEntryReader {
            archive_plan,
            archive_size,
            toc: self,
            file_index: rec.file_index,
            block_index,
            segment_index,
            file_size: rec.size,
        });
        MaybeAsync::ready(Ok(BlobPlan::from_reader(
            reader,
            LogicalRange::exact(0, rec.size),
        )))
    }
}

/// Dual-mode random-access reader for compressed / solid / encrypted 7z entries backed by
/// `SevenzToc::block_streams` (one continuous live stream per `block_index`).
struct SevenzEntryReader {
    archive_plan: BlobPlan,
    archive_size: u64,
    toc: Arc<SevenzToc>,
    file_index: usize,
    block_index: usize,
    segment_index: usize,
    file_size: u64,
}

fn verify_7z_block_password(
    archive_plan: &BlobPlan,
    archive_size: u64,
    archive: &Archive,
    block_index: usize,
    memory_limit_bytes: u64,
    password: Option<&str>,
    ctx: &IoCtx,
) -> VfsResult<()> {
    ctx.cancel.check()?;
    let pw = make_password(password);
    let mut src = BlobPlanReadSeek::new(archive_plan.clone(), ctx.clone(), archive_size);
    let limits = build_sevenz_limits(memory_limit_bytes);
    let mut dec = BlockDecoder::with_limits(1, block_index, archive, &pw, &mut src, limits);
    dec.set_input_complete(true);
    const MAX_PROBE_ENTRY_BYTES: u64 = 4 * 1024 * 1024;
    let res = dec.for_each_entries_direct(&mut |entry, reader| {
        if !entry.has_stream || entry.size == 0 {
            return Ok(true);
        }
        let mut buf = [0u8; 8192];
        let mut total = 0u64;
        loop {
            if ctx.cancel.is_cancelled() {
                return Err(sevenz_turbo::Error::Cancelled);
            }
            let n = reader
                .read(&mut buf)
                .map_err(|e| sevenz_turbo::Error::Io(e, "7z password probe".into()))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total >= MAX_PROBE_ENTRY_BYTES {
                break;
            }
        }
        Ok(false)
    });
    match res {
        Ok(_) => Ok(()),
        Err(sevenz_turbo::Error::Cancelled) => Err(VfsError::cancelled()),
        Err(sevenz_turbo::Error::Io(ref e, _)) if e.kind() == io::ErrorKind::Interrupted => {
            Err(VfsError::cancelled())
        }
        Err(e) => Err(VfsError::new(
            VfsErrorKind::PermissionDenied,
            format!("7z password candidate failed: {e}"),
        )),
    }
}

fn open_sevenz_block_stream(
    archive_plan: BlobPlan,
    archive_size: u64,
    toc: &SevenzToc,
    block_index: usize,
    ctx: &IoCtx,
) -> VfsResult<ChannelStreamReader> {
    let resolved_pw = toc.resolve_block_password(&archive_plan, archive_size, block_index, ctx)?;
    // Capture only `Arc<Archive>` + scalar `memory_limit_bytes` (never `Arc<SevenzToc>`), so a
    // parked decoder thread cannot form a reference cycle keeping an evicted `SevenzToc` alive.
    let archive = Arc::clone(&toc.archive);
    let memory_limit_bytes = toc.memory_limit_bytes;
    ChannelStreamReader::spawn(
        "anymount-7z-block",
        ctx.cancel.clone(),
        move |mut writer, stream_cancel| {
            let stream_ctx = IoCtx::new(stream_cancel);
            let mut src = BlobPlanReadSeek::new(archive_plan, stream_ctx, archive_size);
            let pw = make_password(resolved_pw.as_deref());

            let limits = build_sevenz_limits(memory_limit_bytes);
            let threads = std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(1)
                .clamp(1, 8);
            let mut dec = BlockDecoder::with_limits(
                threads,
                block_index,
                &archive,
                &pw,
                &mut src,
                limits,
            );
            dec.set_input_complete(true);
            let res = dec.for_each_entries_direct(&mut |entry, reader| {
                if writer.is_stopped() {
                    return Ok(false);
                }
                if entry.has_stream && entry.size > 0 {
                    match reader.write_rest(&mut writer).and_then(|_| writer.flush()) {
                        Ok(()) => {}
                        Err(e)
                            if e.kind() == io::ErrorKind::BrokenPipe || writer.is_stopped() =>
                        {
                            return Ok(false);
                        }
                        Err(e) => {
                            return Err(sevenz_turbo::Error::Io(
                                e,
                                "7z block stream pump".into(),
                            ));
                        }
                    }
                }
                Ok(!writer.is_stopped())
            });
            if let Err(e) = res {
                let kind = match &e {
                    sevenz_turbo::Error::PasswordRequired
                    | sevenz_turbo::Error::MaybeBadPassword(_) => io::ErrorKind::PermissionDenied,
                    sevenz_turbo::Error::Cancelled => io::ErrorKind::Interrupted,
                    _ => io::ErrorKind::Other,
                };
                writer.send_err(io::Error::new(kind, e.to_string()));
            }
        },
    )
    .map_err(|e| VfsError::new(VfsErrorKind::Io, format!("spawn 7z stream thread failed: {e}")))
}

fn open_sevenz_positional_runs(
    runs: Arc<[PositionalLzma2Run]>,
    start_idx: usize,
    ctx: &IoCtx,
) -> VfsResult<(u64, ChannelStreamReader)> {
    let start_pos = runs[start_idx].output_offset();
    let reader = ChannelStreamReader::spawn(
        "anymount-7z-lzma2-run",
        ctx.cancel.clone(),
        move |mut writer, _stream_cancel| {
            let stop = writer.stop_flag();
            for run in &runs[start_idx..] {
                if writer.is_stopped() {
                    return;
                }
                match run
                    .clone()
                    .decode(&stop, &mut |_offset, data| writer.write(data))
                {
                    Ok(_) => {
                        if let Err(e) = writer.flush() {
                            if e.kind() == io::ErrorKind::BrokenPipe || writer.is_stopped() {
                                return;
                            }
                            writer.send_err(e);
                            return;
                        }
                    }
                    Err(sevenz_turbo::Error::Cancelled) => return,
                    Err(_) if writer.is_stopped() => return,
                    Err(e) => {
                        writer.send_err(io::Error::other(e.to_string()));
                        return;
                    }
                }
            }
        },
    )
    .map_err(|e| {
        VfsError::new(
            VfsErrorKind::Io,
            format!("spawn 7z positional run thread failed: {e}"),
        )
    })?;
    Ok((start_pos, reader))
}

fn open_sevenz_stream(
    archive_plan: BlobPlan,
    archive_size: u64,
    toc: &SevenzToc,
    block_index: usize,
    seek_run: Option<Lzma2SeekTarget>,
    ctx: &IoCtx,
) -> VfsResult<(u64, ChannelStreamReader)> {
    if let Some((runs, start_idx)) = seek_run {
        return open_sevenz_positional_runs(runs, start_idx, ctx);
    }
    open_sevenz_block_stream(archive_plan, archive_size, toc, block_index, ctx).map(|r| (0, r))
}

impl SevenzEntryReader {
    fn target_key(&self) -> DecodedEntryKey {
        DecodedEntryKey {
            fingerprint: self.toc.fingerprint,
            entry_index: self.file_index,
        }
    }

    fn resolve_seek<'a>(
        toc: &'a SevenzToc,
        block_index: usize,
        segment_index: usize,
        offset: u64,
        ctx: &IoCtx,
    ) -> VfsResult<(&'a [SolidStreamSegment], u64, Option<Lzma2SeekTarget>)> {
        let segments = &toc.block_segments[block_index];
        let req_start = segments[segment_index]
            .stream_offset
            .saturating_add(offset);
        let seek_run = toc.resolve_lzma2_seek(block_index, req_start, ctx)?;
        let seek_floor = seek_run
            .as_ref()
            .map_or(0, |(runs, idx)| runs[*idx].output_offset());
        Ok((segments, seek_floor, seek_run))
    }
}

impl BlobReader for SevenzEntryReader {
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        ctx.cancel.check()?;
        if dst.is_empty() || offset >= self.file_size {
            return Ok(ReadIntoOut::Filled(0));
        }

        if let Some(cached) = self.toc.decode_pool.get(self.target_key()) {
            let slice = slice_bytes(&cached, offset, dst.len());
            dst[..slice.len()].copy_from_slice(&slice);
            return Ok(ReadIntoOut::Filled(slice.len()));
        }

        let (segments, seek_floor, seek_run) =
            Self::resolve_seek(&self.toc, self.block_index, self.segment_index, offset, ctx)?;
        let n = self.toc.block_streams.read_entry_into(
            self.block_index as u64,
            segments,
            self.segment_index,
            offset,
            dst,
            seek_floor,
            &self.toc.decode_pool,
            self.toc.fingerprint,
            ctx,
            || {
                open_sevenz_stream(
                    self.archive_plan.clone(),
                    self.archive_size,
                    &self.toc,
                    self.block_index,
                    seek_run,
                    ctx,
                )
            },
            |r| r.set_request_cancel(ctx.cancel.clone()),
        )?;
        Ok(ReadIntoOut::Filled(n))
    }

    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 || offset >= self.file_size {
            return MaybeAsync::ready(Ok(Bytes::new()));
        }

        if let Some(cached) = self.toc.decode_pool.get(self.target_key()) {
            return MaybeAsync::ready(Ok(slice_bytes(&cached, offset, len)));
        }

        let archive_plan = self.archive_plan.clone();
        let archive_size = self.archive_size;
        let toc = Arc::clone(&self.toc);
        let block_index = self.block_index;
        let segment_index = self.segment_index;
        let ctx = ctx.clone();

        MaybeAsync::pending(async move {
            blocking::unblock(move || {
                ctx.cancel.check()?;
                let (segments, seek_floor, seek_run) =
                    Self::resolve_seek(&toc, block_index, segment_index, offset, &ctx)?;
                toc.block_streams.read_entry_window(
                    block_index as u64,
                    segments,
                    segment_index,
                    offset,
                    len,
                    seek_floor,
                    &toc.decode_pool,
                    toc.fingerprint,
                    &ctx,
                    || {
                        open_sevenz_stream(
                            archive_plan.clone(),
                            archive_size,
                            &toc,
                            block_index,
                            seek_run,
                            &ctx,
                        )
                    },
                    |r| r.set_request_cancel(ctx.cancel.clone()),
                )
            })
            .await
        })
    }
}

fn make_password(pw: Option<&str>) -> Password {
    match pw {
        Some(s) if !s.is_empty() => Password::from(s),
        _ => Password::empty(),
    }
}

fn nt_time_to_timestamp(t: NtTime) -> Option<Timestamp> {
    Timestamp::from_windows_filetime(t.into())
}

fn entry_timestamps(entry: &sevenz_turbo::ArchiveEntry, fallback: Timestamps) -> Timestamps {
    let created = if entry.has_creation_date {
        nt_time_to_timestamp(entry.creation_date).or(fallback.created)
    } else {
        fallback.created
    };
    let modified = if entry.has_last_modified_date {
        nt_time_to_timestamp(entry.last_modified_date).or(fallback.modified)
    } else {
        fallback.modified
    };
    let accessed = if entry.has_access_date {
        nt_time_to_timestamp(entry.access_date).or(fallback.accessed)
    } else {
        fallback.accessed
    };
    Timestamps {
        created,
        modified,
        accessed,
        changed: modified.or(fallback.changed),
    }
}

fn map_sevenz_err(err: sevenz_turbo::Error) -> VfsError {
    match err {
        sevenz_turbo::Error::PasswordRequired | sevenz_turbo::Error::MaybeBadPassword(_) => {
            VfsError::new(
                VfsErrorKind::PermissionDenied,
                format!("7z password required or incorrect: {err}"),
            )
        }
        sevenz_turbo::Error::Cancelled => VfsError::cancelled(),
        sevenz_turbo::Error::Io(ref io_err, _) if io_err.kind() == io::ErrorKind::Interrupted => {
            VfsError::cancelled()
        }
        sevenz_turbo::Error::LimitExceeded { .. } => VfsError::new(
            VfsErrorKind::OutOfSpace,
            format!("7z exceeds configured memory_limit / structural limit: {err}"),
        ),
        other => VfsError::corrupt_archive(format!("7z error: {other}")),
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_7z_toc(
    plan: BlobPlan,
    ctx: IoCtx,
    archive_size: u64,
    fp: BlobFingerprint,
    passwords: PasswordList,
    password_cache: Arc<PasswordProbeCache>,
    dup_policy: DuplicateEntryPolicy,
    memory_limit_bytes: u64,
    solid_order_grace: Duration,
    decode_pool: Arc<DecodedEntryCache>,
    fallback_ts: Timestamps,
) -> VfsResult<SevenzToc> {
    if archive_size < SIGNATURE_HEADER_SIZE {
        return Err(VfsError::corrupt_archive("file too small to be a 7z archive"));
    }
    ctx.cancel.check()?;

    let limits = build_sevenz_limits(memory_limit_bytes);
    let (mut archive, matched_header_pw) =
        probe_password_pool(fp, &passwords, &password_cache, &ctx, true, |cand| {
            let mut src = BlobPlanReadSeek::new(plan.clone(), ctx.clone(), archive_size);
            let pw = make_password(cand);
            Archive::read_with_limits(&mut src, &pw, &limits).map_err(map_sevenz_err)
        })?;

    let mut block_stream_counts = vec![0usize; archive.blocks.len()];
    for (file_index, entry) in archive.files.iter().enumerate() {
        if entry.has_stream
            && let Some(Some(bidx)) = archive.stream_map.file_block_index.get(file_index)
            && let Some(cnt) = block_stream_counts.get_mut(*bidx)
        {
            *cnt += 1;
        }
    }

    let mut builder = ArchiveTreeBuilder::with_capacity(dup_policy, archive.files.len());
    let mut records = Vec::with_capacity(archive.files.len());

    for (file_index, entry) in archive.files.iter().enumerate() {
        if entry.is_anti_item {
            continue;
        }
        if entry.is_directory || entry.name.ends_with('/') || entry.name.ends_with('\\') {
            builder.insert_dir(&entry.name)?;
            continue;
        }

        let rec_idx = records.len();
        let ts = entry_timestamps(entry, fallback_ts);
        if builder.insert_file(&entry.name, rec_idx, entry.size, ts)? {
            let block_index = archive
                .stream_map
                .file_block_index
                .get(file_index)
                .copied()
                .flatten();
            let copy_data_offset = detect_zero_copy_offset(
                &archive,
                entry,
                block_index,
                &block_stream_counts,
                archive_size,
            );
            records.push(SevenzEntryRecord {
                file_index,
                size: entry.size,
                has_stream: entry.has_stream,
                block_index,
                segment_index: None,
                copy_data_offset,
            });
        }
    }

    let tree = builder.finish();
    let mut valid_file_indices = vec![false; archive.files.len()];
    for entry_id in tree.entry_ids() {
        valid_file_indices[records[entry_id].file_index] = true;
    }

    // All paths now live inside the compact Arena `ArchiveTree`; release `sevenz-turbo`'s
    // redundant per-entry `String` buffers immediately (`BlockDecoder` never reads `entry.name`).
    for entry in &mut archive.files {
        entry.name = String::new();
    }

    let mut file_to_seg = vec![None; archive.files.len()];
    let mut block_segments = vec![Vec::new(); archive.blocks.len()];
    let mut block_offsets = vec![0u64; archive.blocks.len()];
    for (file_index, entry) in archive.files.iter().enumerate() {
        if entry.has_stream
            && entry.size > 0
            && let Some(Some(bidx)) = archive.stream_map.file_block_index.get(file_index)
            && let Some(segs) = block_segments.get_mut(*bidx)
        {
            let seg_idx = segs.len();
            file_to_seg[file_index] = Some(seg_idx);
            let stream_offset = block_offsets[*bidx];
            segs.push(SolidStreamSegment {
                entry_index: file_index,
                stream_offset,
                size: entry.size,
                cacheable: valid_file_indices[file_index],
            });
            block_offsets[*bidx] = stream_offset.saturating_add(entry.size);
        }
    }
    for rec in &mut records {
        rec.segment_index = file_to_seg.get(rec.file_index).copied().flatten();
    }

    let archive = Arc::new(archive);
    let mut read_at: Option<Arc<dyn ReadAt>> = None;
    let positional_blocks: Vec<Option<PositionalBlockIndex>> = (0..archive.blocks.len())
        .map(|bidx| {
            if archive.blocks[bidx].get_unpack_size() < MIN_LZMA2_SEEK_BLOCK_BYTES {
                return None;
            }
            let source = Arc::clone(read_at.get_or_insert_with(|| {
                Arc::new(BlobPlanReadAt {
                    plan: plan.clone(),
                    size: archive_size,
                })
            }));
            let folder = PositionalLzma2Folder::new(
                Arc::clone(&archive),
                Arc::clone(&source),
                bidx,
                limits.clone(),
            )
            .ok()
            .flatten()?;
            if folder.packed_range().size > MAX_LZMA2_SCAN_PACKED_BYTES {
                return None;
            }
            Some(PositionalBlockIndex {
                folder,
                source,
                runs: Mutex::new(LazyLzma2Runs::Unscanned),
            })
        })
        .collect();

    let seg_count: usize = block_segments.iter().map(Vec::len).sum();
    let approx_bytes = tree.approx_bytes()
        + archive.files.len() * std::mem::size_of::<sevenz_turbo::ArchiveEntry>()
        + records.len() * std::mem::size_of::<SevenzEntryRecord>()
        + seg_count * std::mem::size_of::<SolidStreamSegment>();

    let initial_resolved = matched_header_pw.map(Some);
    Ok(SevenzToc {
        fingerprint: fp,
        archive,
        tree,
        records,
        block_segments,
        positional_blocks,
        block_streams: SolidStreamPool::with_order_grace(
            MAX_LIVE_BLOCK_STREAMS,
            solid_order_grace,
        ),
        passwords,
        password_cache,
        resolved_password: Mutex::new(initial_resolved),
        memory_limit_bytes,
        decode_pool,
        approx_bytes,
    })
}

fn detect_zero_copy_offset(
    archive: &Archive,
    entry: &sevenz_turbo::ArchiveEntry,
    block_index: Option<usize>,
    block_stream_counts: &[usize],
    archive_size: u64,
) -> Option<u64> {
    if !entry.has_stream || entry.size == 0 {
        return None;
    }
    let bidx = block_index?;
    if block_stream_counts.get(bidx).copied() != Some(1) {
        return None;
    }
    let block = archive.blocks.get(bidx)?;
    if block.coders.len() != 1
        || block.coders[0].encoder_method_id() != EncoderMethod::ID_COPY
        || block.get_unpack_size() != entry.size
    {
        return None;
    }
    let pack_idx = *archive.stream_map.block_first_pack_stream_index().get(bidx)?;
    let pack_off = *archive.stream_map.pack_stream_offsets().get(pack_idx)?;
    let pack_size = *archive.pack_sizes().get(pack_idx)?;
    if entry.size > pack_size {
        return None;
    }
    let data_offset = SIGNATURE_HEADER_SIZE
        .checked_add(archive.pack_pos())?
        .checked_add(pack_off)?;
    let data_end = data_offset.checked_add(entry.size)?;
    if data_end > archive_size {
        return None;
    }
    Some(data_offset)
}

/// Pluggable 7z [`ArchiveFormat`] driver for [`anymount_archive::UnpackNode`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SevenzFormat;

impl SevenzFormat {
    pub fn new() -> Self {
        Self
    }
}

impl ArchiveFormat for SevenzFormat {
    fn id(&self) -> &str {
        "7z"
    }

    fn default_suffixes(&self) -> Vec<String> {
        vec![".7z".to_string()]
    }

    fn matches_magic(&self, header: &[u8]) -> bool {
        header.starts_with(&SEVENZ_MAGIC)
    }

    fn options_tag(&self, opts: &ArchiveParseOpts) -> u64 {
        NodeKey::ROOT_SEED
            .derive_bytes(b"7z")
            .derive(opts.duplicate_policy.as_u64())
            .derive(opts.passwords.pool_hash())
            .as_u64()
    }

    fn parse_toc(
        &self,
        input: ArchiveInput,
        opts: &ArchiveParseOpts,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Arc<dyn ArchiveToc>>> {
        let passwords = opts.passwords.clone();
        let password_cache = Arc::clone(&opts.password_cache);
        let dup_policy = opts.duplicate_policy;
        let memory_limit_bytes = opts.memory_limit_bytes.max(1024 * 1024);
        let solid_order_grace = opts.solid_order_grace;
        let decode_pool = Arc::clone(&opts.decode_pool);
        let ctx = ctx.clone();

        MaybeAsync::pending(async move {
            let toc = blocking::unblock(move || {
                parse_7z_toc(
                    input.plan,
                    ctx,
                    input.size,
                    input.fingerprint,
                    passwords,
                    password_cache,
                    dup_policy,
                    memory_limit_bytes,
                    solid_order_grace,
                    decode_pool,
                    input.timestamps,
                )
            })
            .await?;
            Ok(Arc::new(toc) as Arc<dyn ArchiveToc>)
        })
    }
}

/// Register the `"7z"` format driver into an [`ArchiveRegistry`].
pub fn register_format(registry: &mut ArchiveRegistry) {
    registry.register(SevenzFormat::new());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::time::Instant;

    use anymount_core::{BlobExecutor, VfsPath};
    use sevenz_turbo::{ArchiveEntry, ArchiveWriter, EncoderConfiguration};

    #[test]
    fn sevenz_toc_drops_and_stops_parked_decoder_thread_without_reference_cycle() {
        let payload: Vec<u8> = (0usize..2_500_000)
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 5)) & 0xFF) as u8)
            .collect();
        let mut raw = Cursor::new(Vec::new());
        let mut writer = ArchiveWriter::new(&mut raw).expect("create 7z writer");
        writer.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::LZMA2)]);
        writer
            .push_archive_entries(
                vec![ArchiveEntry::new_file("big.bin")],
                vec![sevenz_turbo::SourceReader::new(Cursor::new(payload.clone()))],
            )
            .expect("push solid 7z entry");
        writer.finish().expect("finish 7z");
        let bytes = raw.into_inner();
        let archive_size = bytes.len() as u64;
        let archive_plan = BlobPlan::from_memory(Bytes::from(bytes));

        let ctx = IoCtx::default();
        let decode_pool = DecodedEntryCache::new(0);
        let toc = Arc::new(
            parse_7z_toc(
                archive_plan.clone(),
                ctx.clone(),
                archive_size,
                BlobFingerprint {
                    key: NodeKey::ROOT_SEED.derive(0x7E01),
                    size: Some(archive_size),
                    modified: None,
                    changed: None,
                    transform_hash: 0,
                },
                PasswordList::empty(),
                PasswordProbeCache::new(),
                DuplicateEntryPolicy::LastWins,
                256 * 1024 * 1024,
                Duration::ZERO,
                Arc::clone(&decode_pool),
                Timestamps::default(),
            )
            .expect("parse 7z toc"),
        );
        let weak_toc = Arc::downgrade(&toc);
        let weak_archive = Arc::downgrade(&toc.archive);

        let entry = toc
            .tree()
            .get_entry(&VfsPath::parse_posix("/big.bin").unwrap(), false)
            .expect("big.bin in tree");
        let entry_plan = futures_lite::future::block_on(
            Arc::clone(&toc).open_entry(&entry, archive_plan, archive_size, &ctx),
        )
        .expect("open_entry");

        // Read only 4 KiB of a 2.5 MiB solid stream so the producer thread blocks mid-stream on
        // the bounded 1 MiB channel and stays parked inside `SevenzToc::block_streams`.
        let head = futures_lite::future::block_on(BlobExecutor::read_owned(&entry_plan, &ctx, 0, 4096))
            .expect("read head");
        assert_eq!(head.as_ref(), &payload[..4096]);
        assert_eq!(toc.block_streams.opens(), 1);

        drop(entry_plan);
        drop(toc);

        // With no reference cycle, `SevenzToc` must drop immediately and wake/exit the thread.
        assert!(
            weak_toc.upgrade().is_none(),
            "SevenzToc leaked via reference cycle with parked decoder thread"
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while weak_archive.upgrade().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            weak_archive.upgrade().is_none(),
            "parked 7z decoder thread did not exit and release Arc<Archive>"
        );
    }
}
