//! Pure-Rust Apache-2.0 RAR (RAR 1.3–5/7, solid, AES) [`ArchiveFormat`] driver powered by
//! `rars`, with `path-charset` `0x5C`-safe legacy filename decoding, zero-copy `subrange`
//! for stored unencrypted members, and stream-level live cursors via [`SolidStreamPool`].

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::io::{self, Read, Write};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use anymount_archive::{
    ArchiveEntryMeta, ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveRegistry, ArchiveToc,
    ArchiveTree, ArchiveTreeBuilder, BlobPlanReadSeek, ChannelStreamReader, ChannelStreamWriter,
    DecodedEntryCache, DecodedEntryKey, DuplicateEntryPolicy, PasswordList, PasswordProbeCache,
    SolidStreamPool, SolidStreamSegment, hash_encoding_tag, probe_password_pool, slice_bytes,
};
use anymount_core::{
    BlobFingerprint, BlobPlan, BlobReader, Bytes, CancelToken, IoCtx, LogicalRange, MaybeAsync,
    NodeKey, ReadIntoOut, Timestamp, Timestamps, VfsError, VfsErrorKind, VfsResult,
};
use path_charset::{CharsetDetector, CharsetPolicy, RawPath, resolve_paths};
use rars::{
    Archive as RarArchive, ArchiveReadOptions, ArchiveReader, Error as RarError,
    ErrorKind as RarErrorKind, ExtractionDecision, ReadCancellation,
};

const RAR4_MAGIC: [u8; 7] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x00];
const RAR5_MAGIC: [u8; 8] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00];
const RAR14_MAGIC: [u8; 4] = *b"RE~^";
const DEFAULT_MAX_HEADER_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LIVE_RAR_STREAMS: usize = 8;

#[derive(Debug, Clone)]
struct RarEntryRecord {
    member_index: usize,
    unpacked_size: u64,
    is_encrypted: bool,
    /// Index into `RarToc::solid_segments` when `is_solid == true`.
    solid_segment_index: Option<usize>,
    /// Populated when unencrypted, stored without compression, non-split, and packed range matches
    /// `unpacked_size` for zero-copy `BlobPlan::subrange`.
    stored_data_offset: Option<u64>,
}

enum RarStreamReader {
    /// Continuous single stream spanning all payload members of a solid RAR archive.
    Solid(ChannelStreamReader),
    /// Per-member streaming reader for non-solid RAR archives.
    Member(rars::MemberReader),
}

impl Read for RarStreamReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Solid(r) => r.read(buf),
            Self::Member(r) => r.read(buf),
        }
    }
}

struct SharedChannelWrite(Rc<RefCell<ChannelStreamWriter>>);

impl Write for SharedChannelWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.borrow_mut().flush()
    }
}

struct RarToc {
    fingerprint: BlobFingerprint,
    archive: Arc<RarArchive>,
    is_solid: bool,
    has_encrypted_members: bool,
    /// Continuous archive-order payload segments for solid RAR streams.
    solid_segments: Vec<SolidStreamSegment>,
    /// Stream-level live decompression pool (`stream_id = 0` for solid RAR, `member_index` for non-solid).
    streams: SolidStreamPool<RarStreamReader>,
    tree: ArchiveTree,
    records: Vec<RarEntryRecord>,
    passwords: PasswordList,
    password_cache: Arc<PasswordProbeCache>,
    /// Cached data-phase password resolution (`None` = not yet probed, `Some(Some(pw))` = winner,
    /// `Some(None)` = exhausted). Pre-populated when header encryption already resolved a password.
    resolved_password: Mutex<Option<Option<Arc<str>>>>,
    max_dictionary_bytes: u64,
    decode_pool: Arc<DecodedEntryCache>,
    approx_bytes: usize,
}

impl RarToc {
    fn resolve_data_password(
        &self,
        probe_member_index: Option<usize>,
        ctx: &IoCtx,
    ) -> VfsResult<Option<Arc<[u8]>>> {
        let needs_pw = match probe_member_index {
            Some(idx) => self
                .records
                .iter()
                .find(|r| r.member_index == idx)
                .is_some_and(|r| r.is_encrypted),
            None => self.has_encrypted_members,
        };
        if !needs_pw {
            return Ok(None);
        }
        let mut guard = self
            .resolved_password
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref resolved) = *guard {
            return match resolved {
                Some(pw) => Ok(Some(Arc::<[u8]>::from(pw.as_bytes()))),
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
                verify_rar_data_password(
                    &self.archive,
                    self.is_solid,
                    probe_member_index,
                    self.max_dictionary_bytes,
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
        Ok(matched.map(|pw| Arc::<[u8]>::from(pw.as_bytes())))
    }
}

impl fmt::Debug for RarToc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RarToc")
            .field("fingerprint", &self.fingerprint)
            .field("entries", &self.tree.entry_count())
            .field("is_solid", &self.is_solid)
            .field("streams", &self.streams)
            .field("approx_bytes", &self.approx_bytes)
            .finish()
    }
}

impl ArchiveToc for RarToc {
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
        _archive_size: u64,
        _ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<BlobPlan>> {
        let Some(rec) = self.records.get(entry.entry_id).cloned() else {
            return MaybeAsync::ready(Err(VfsError::not_found(format!(
                "RAR record missing for {}",
                entry.path
            ))));
        };

        if rec.unpacked_size == 0 {
            return MaybeAsync::ready(Ok(BlobPlan::from_memory(Bytes::new())));
        }

        if let Some(stored_offset) = rec.stored_data_offset {
            return MaybeAsync::ready(
                archive_plan.subrange(LogicalRange::exact(stored_offset, rec.unpacked_size)),
            );
        }

        let reader = Arc::new(RarEntryReader {
            toc: self,
            member_index: rec.member_index,
            solid_segment_index: rec.solid_segment_index,
            file_size: rec.unpacked_size,
        });
        MaybeAsync::ready(Ok(BlobPlan::from_reader(
            reader,
            LogicalRange::exact(0, rec.unpacked_size),
        )))
    }
}

/// Dual-mode random-access reader for compressed / solid / encrypted RAR entries backed by
/// `RarToc::streams` (one continuous live stream for solid RAR; per-member live cursor otherwise).
struct RarEntryReader {
    toc: Arc<RarToc>,
    member_index: usize,
    solid_segment_index: Option<usize>,
    file_size: u64,
}

struct ProbeSink {
    seen: usize,
    limit: usize,
    cancel: CancelToken,
}

impl Write for ProbeSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        self.seen = self.seen.saturating_add(buf.len());
        if self.seen >= self.limit {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "probe_ok"));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn verify_rar_data_password(
    archive: &RarArchive,
    is_solid: bool,
    member_index: Option<usize>,
    max_dictionary_bytes: u64,
    password: Option<&str>,
    ctx: &IoCtx,
) -> VfsResult<()> {
    ctx.cancel.check()?;
    let pw_bytes = password.map(str::as_bytes);
    const MAX_PROBE_BYTES: usize = 64 * 1024;
    if !is_solid
        && let Some(idx) = member_index
    {
        let mut opts = ArchiveReadOptions::with_optional_password(pw_bytes);
        opts.rar50_dictionary_size_limit = Some(max_dictionary_bytes);
        let mut reader = archive.open_member(idx, opts).map_err(|e| {
            if ctx.cancel.is_cancelled() {
                VfsError::cancelled()
            } else {
                map_rar_err(e)
            }
        })?;
        let mut buf = [0u8; 8192];
        let mut total = 0usize;
        while total < MAX_PROBE_BYTES {
            ctx.cancel.check()?;
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    return Err(VfsError::cancelled());
                }
                Err(e) => {
                    return Err(VfsError::new(
                        VfsErrorKind::PermissionDenied,
                        format!("RAR password candidate failed: {e}"),
                    ));
                }
            }
        }
        return Ok(());
    }

    // Solid RAR: extract up to 64 KiB of the first encrypted payload member, then stop cleanly.
    let mut opts = ArchiveReadOptions::with_optional_password(pw_bytes);
    opts.rar50_dictionary_size_limit = Some(max_dictionary_bytes);
    let mut verified = false;
    let res = archive.extract_with_control(opts, |member| {
        if ctx.cancel.is_cancelled() {
            return Ok(ExtractionDecision::Stop);
        }
        if verified {
            return Ok(ExtractionDecision::Stop);
        }
        if !member.meta.has_payload() || member.meta.unpacked_size == 0 {
            return Ok(ExtractionDecision::Skip);
        }
        verified = true;
        Ok(ExtractionDecision::Extract(Box::new(ProbeSink {
            seen: 0,
            limit: MAX_PROBE_BYTES,
            cancel: ctx.cancel.clone(),
        })))
    });
    match res {
        Ok(_) => Ok(()),
        Err(e) if ctx.cancel.is_cancelled() || e.kind() == RarErrorKind::Cancelled => {
            Err(VfsError::cancelled())
        }
        Err(e) if e.to_string().contains("probe_ok") => Ok(()),
        Err(e) => Err(VfsError::new(
            VfsErrorKind::PermissionDenied,
            format!("RAR solid password candidate failed: {e}"),
        )),
    }
}

fn open_rar_solid_stream(toc: &RarToc, ctx: &IoCtx) -> VfsResult<RarStreamReader> {
    let resolved_pw = toc.resolve_data_password(None, ctx)?;
    // Capture only `Arc<RarArchive>` + scalar `max_dictionary_bytes` (never `Arc<RarToc>`), so a
    // parked solid decoder thread cannot form a reference cycle keeping an evicted `RarToc` alive.
    let archive = Arc::clone(&toc.archive);
    let max_dictionary_bytes = toc.max_dictionary_bytes;
    let reader = ChannelStreamReader::spawn(
        "anymount-rar-solid",
        ctx.cancel.clone(),
        move |writer, _stream_cancel| {
            let shared = Rc::new(RefCell::new(writer));
            let mut opts = ArchiveReadOptions::with_optional_password(resolved_pw.as_deref());
            opts.rar50_dictionary_size_limit = Some(max_dictionary_bytes);
            let res = archive.extract_with_control(opts, |member| {
                if shared.borrow().is_stopped() {
                    return Ok(ExtractionDecision::Stop);
                }
                if !member.meta.has_payload() || member.meta.unpacked_size == 0 {
                    return Ok(ExtractionDecision::Skip);
                }
                Ok(ExtractionDecision::Extract(Box::new(SharedChannelWrite(
                    Rc::clone(&shared),
                ))))
            });
            let _ = shared.borrow_mut().flush();
            if let Err(e) = res {
                let kind = match e.kind() {
                    RarErrorKind::PasswordRequired | RarErrorKind::BadPassword => {
                        io::ErrorKind::PermissionDenied
                    }
                    RarErrorKind::Cancelled => io::ErrorKind::Interrupted,
                    _ => io::ErrorKind::Other,
                };
                shared.borrow().send_err(io::Error::new(kind, e.to_string()));
            }
        },
    )
    .map_err(|e| VfsError::new(VfsErrorKind::Io, format!("spawn RAR stream thread failed: {e}")))?;
    Ok(RarStreamReader::Solid(reader))
}

fn open_rar_member_stream(
    toc: &RarToc,
    member_index: usize,
    ctx: &IoCtx,
) -> VfsResult<(u64, RarStreamReader)> {
    // `rars::Archive::open_member` cancels via `Drop` on `MemberReader`
    // and explicitly rejects `.with_cancellation(...)`.
    let resolved_pw = toc.resolve_data_password(Some(member_index), ctx)?;
    let mut opts = ArchiveReadOptions::with_optional_password(resolved_pw.as_deref());
    opts.rar50_dictionary_size_limit = Some(toc.max_dictionary_bytes);
    toc.archive
        .open_member(member_index, opts)
        .map(|r| (0, RarStreamReader::Member(r)))
        .map_err(|e| {
            if ctx.cancel.is_cancelled() {
                VfsError::cancelled()
            } else {
                map_rar_err(e)
            }
        })
}

fn prepare_rar_reader(r: &mut RarStreamReader, ctx: &IoCtx) {
    if let RarStreamReader::Solid(sr) = r {
        sr.set_request_cancel(ctx.cancel.clone());
    }
}

impl RarEntryReader {
    fn target_key(&self) -> DecodedEntryKey {
        DecodedEntryKey {
            fingerprint: self.toc.fingerprint,
            entry_index: self.member_index,
        }
    }

    fn single_segment(member_index: usize, file_size: u64) -> [SolidStreamSegment; 1] {
        [SolidStreamSegment {
            entry_index: member_index,
            stream_offset: 0,
            size: file_size,
            cacheable: true,
        }]
    }
}

impl BlobReader for RarEntryReader {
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

        let n = if self.toc.is_solid
            && let Some(seg_idx) = self.solid_segment_index
        {
            self.toc.streams.read_entry_into(
                0,
                &self.toc.solid_segments,
                seg_idx,
                offset,
                dst,
                0,
                &self.toc.decode_pool,
                self.toc.fingerprint,
                ctx,
                || open_rar_solid_stream(&self.toc, ctx).map(|r| (0, r)),
                |r| prepare_rar_reader(r, ctx),
            )?
        } else {
            let single_seg = Self::single_segment(self.member_index, self.file_size);
            self.toc.streams.read_entry_into(
                self.member_index as u64,
                &single_seg,
                0,
                offset,
                dst,
                0,
                &self.toc.decode_pool,
                self.toc.fingerprint,
                ctx,
                || open_rar_member_stream(&self.toc, self.member_index, ctx),
                |_| {},
            )?
        };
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

        let toc = Arc::clone(&self.toc);
        let target_index = self.member_index;
        let solid_seg_idx = self.solid_segment_index;
        let file_size = self.file_size;
        let ctx = ctx.clone();

        MaybeAsync::pending(async move {
            blocking::unblock(move || {
                ctx.cancel.check()?;
                if toc.is_solid
                    && let Some(seg_idx) = solid_seg_idx
                {
                    return toc.streams.read_entry_window(
                        0,
                        &toc.solid_segments,
                        seg_idx,
                        offset,
                        len,
                        0,
                        &toc.decode_pool,
                        toc.fingerprint,
                        &ctx,
                        || open_rar_solid_stream(&toc, &ctx).map(|r| (0, r)),
                        |r| prepare_rar_reader(r, &ctx),
                    );
                }

                let single_seg = Self::single_segment(target_index, file_size);
                toc.streams.read_entry_window(
                    target_index as u64,
                    &single_seg,
                    0,
                    offset,
                    len,
                    0,
                    &toc.decode_pool,
                    toc.fingerprint,
                    &ctx,
                    || open_rar_member_stream(&toc, target_index, &ctx),
                    |_| {},
                )
            })
            .await
        })
    }
}

fn rar_time_to_timestamps(t: Option<rars::Timestamp>, fallback: Timestamps) -> Timestamps {
    let modified = t
        .map(|ts| Timestamp::new(ts.unix_seconds(), ts.nanoseconds()))
        .or(fallback.modified);
    Timestamps {
        created: fallback.created,
        modified,
        accessed: fallback.accessed,
        changed: modified.or(fallback.changed),
    }
}

struct CancelOnDrop(ReadCancellation);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Runs a blocking `rars` operation while forwarding `CancelToken` (and future drops)
/// directly into `rars::ReadCancellation::cancel()`.
async fn run_cancellable_rar<T, F>(cancel: CancelToken, f: F) -> VfsResult<T>
where
    T: Send + 'static,
    F: FnOnce(ReadCancellation) -> VfsResult<T> + Send + 'static,
{
    cancel.check()?;
    let rars_cancel = ReadCancellation::new();
    let _guard = CancelOnDrop(rars_cancel.clone());
    let worker_cancel = rars_cancel.clone();
    let mut work = Box::pin(blocking::unblock(move || f(worker_cancel)));
    let mut cancelled = Box::pin(cancel.cancelled());
    std::future::poll_fn(|cx| {
        if let Poll::Ready(res) = work.as_mut().poll(cx) {
            return Poll::Ready(res);
        }
        if cancelled.as_mut().poll(cx).is_ready() {
            rars_cancel.cancel();
            return Poll::Ready(Err(VfsError::cancelled()));
        }
        Poll::Pending
    })
    .await
}

fn map_rar_err(err: RarError) -> VfsError {
    match err.kind() {
        RarErrorKind::PasswordRequired | RarErrorKind::BadPassword => VfsError::new(
            VfsErrorKind::PermissionDenied,
            format!("RAR password required or incorrect: {err}"),
        ),
        RarErrorKind::Cancelled => VfsError::cancelled(),
        RarErrorKind::UnsupportedFormat | RarErrorKind::UnsupportedFeature => {
            VfsError::new(VfsErrorKind::Unsupported, format!("RAR unsupported: {err}"))
        }
        RarErrorKind::EntryNotFound => VfsError::not_found(format!("RAR entry not found: {err}")),
        _ => VfsError::corrupt_archive(format!("RAR error: {err}")),
    }
}

struct StagedRarMember {
    member_index: usize,
    raw_name: Vec<u8>,
    name_is_unicode: bool,
    is_directory: bool,
    is_redirection: bool,
    is_encrypted: bool,
    has_payload: bool,
    unpacked_size: u64,
    stored_data_offset: Option<u64>,
    timestamps: Timestamps,
}

#[allow(clippy::too_many_arguments)]
fn parse_rar_toc(
    plan: BlobPlan,
    ctx: IoCtx,
    rars_cancel: ReadCancellation,
    archive_size: u64,
    fp: BlobFingerprint,
    passwords: PasswordList,
    password_cache: Arc<PasswordProbeCache>,
    dup_policy: DuplicateEntryPolicy,
    encoding_policy: CharsetPolicy,
    detector: &dyn CharsetDetector,
    max_dictionary_bytes: u64,
    solid_order_grace: std::time::Duration,
    decode_pool: Arc<DecodedEntryCache>,
    fallback_ts: Timestamps,
) -> VfsResult<RarToc> {
    if archive_size < 7 {
        return Err(VfsError::corrupt_archive("file too small to be a RAR archive"));
    }
    ctx.cancel.check()?;

    // Clean `IoCtx::default()` so the cached `rars::Archive` is never poisoned by an earlier
    // request's `CancelToken`; per-request cancellation uses `rars::ReadCancellation`.
    let (archive, matched_header_pw) =
        probe_password_pool(fp, &passwords, &password_cache, &ctx, true, |cand| {
            let reader = BlobPlanReadSeek::new(plan.clone(), IoCtx::default(), archive_size);
            let opts = ArchiveReadOptions::with_optional_password(cand.map(str::as_bytes))
                .with_cancellation(&rars_cancel)
                .with_max_header_bytes(DEFAULT_MAX_HEADER_BYTES);
            ArchiveReader::read_reader_with_options(reader, opts).map_err(|e| {
                if ctx.cancel.is_cancelled() {
                    VfsError::cancelled()
                } else {
                    map_rar_err(e)
                }
            })
        })?;
    let is_solid = archive.is_solid();
    let mut has_encrypted_members = false;

    let mut staged = Vec::new();
    for (member_index, mref) in archive.member_refs().enumerate() {
        let owned = mref.to_owned();
        if owned.meta.is_split_before || owned.meta.is_split_after {
            return Err(VfsError::new(
                VfsErrorKind::Unsupported,
                "split multi-volume RAR archives are not yet supported",
            ));
        }
        if owned.meta.is_encrypted {
            has_encrypted_members = true;
        }
        let packed = mref.packed_range();
        let stored_data_offset = if owned.meta.is_stored
            && !owned.meta.is_encrypted
            && !owned.meta.is_directory
            && !owned.meta.is_redirection
            && owned.meta.unpacked_size > 0
            && packed.end <= archive_size
            && packed.end.saturating_sub(packed.start) == owned.meta.unpacked_size
        {
            Some(packed.start)
        } else {
            None
        };
        staged.push(StagedRarMember {
            member_index,
            raw_name: mref.name_bytes().to_vec(),
            name_is_unicode: mref.name_is_unicode(),
            is_directory: owned.meta.is_directory,
            is_redirection: owned.meta.is_redirection,
            is_encrypted: owned.meta.is_encrypted,
            has_payload: owned.meta.has_payload(),
            unpacked_size: owned.meta.unpacked_size,
            stored_data_offset,
            timestamps: rar_time_to_timestamps(owned.meta.modification_time(), fallback_ts),
        });
    }

    // Decode legacy non-Unicode RAR filenames BEFORE any `\` -> `/` path splitting.
    let raw_descs: Vec<RawPath<'_>> = staged
        .iter()
        .map(|s| RawPath {
            raw_bytes: &s.raw_name,
            hint_utf8: s.name_is_unicode,
            override_utf8: None,
        })
        .collect();
    let (decoded_names, _) = resolve_paths(&raw_descs, encoding_policy, detector)
        .map_err(|e| VfsError::corrupt_archive(e.to_string()))?;

    let mut builder = ArchiveTreeBuilder::with_capacity(dup_policy, staged.len());
    let mut records = Vec::with_capacity(staged.len());
    let mut payload_members: Vec<(usize, u64, bool)> = Vec::new();

    for (member, decoded_name) in staged.into_iter().zip(decoded_names) {
        if member.has_payload && member.unpacked_size > 0 {
            payload_members.push((
                member.member_index,
                member.unpacked_size,
                member.stored_data_offset.is_none(),
            ));
        }
        if member.is_redirection && !member.has_payload {
            continue;
        }
        if member.is_directory || decoded_name.ends_with('/') || decoded_name.ends_with('\\') {
            builder.insert_dir(&decoded_name)?;
            continue;
        }
        let rec_idx = records.len();
        if builder.insert_file(&decoded_name, rec_idx, member.unpacked_size, member.timestamps)? {
            records.push(RarEntryRecord {
                member_index: member.member_index,
                unpacked_size: member.unpacked_size,
                is_encrypted: member.is_encrypted,
                solid_segment_index: None,
                stored_data_offset: member.stored_data_offset,
            });
        }
    }

    let tree = builder.finish();
    let valid_members: HashSet<usize> = tree
        .entry_ids()
        .map(|entry_id| records[entry_id].member_index)
        .collect();

    let mut solid_segments = Vec::new();
    if is_solid {
        let mut member_to_seg = std::collections::HashMap::with_capacity(payload_members.len());
        let mut stream_offset = 0u64;
        for (member_index, unpacked_size, is_compressed) in payload_members {
            let seg_idx = solid_segments.len();
            member_to_seg.insert(member_index, seg_idx);
            solid_segments.push(SolidStreamSegment {
                entry_index: member_index,
                stream_offset,
                size: unpacked_size,
                cacheable: is_compressed && valid_members.contains(&member_index),
            });
            stream_offset = stream_offset.saturating_add(unpacked_size);
        }
        for rec in &mut records {
            rec.solid_segment_index = member_to_seg.get(&rec.member_index).copied();
        }
    }

    let approx_bytes = tree.approx_bytes() + records.len() * 56 + 512;
    let initial_resolved = matched_header_pw.map(Some);
    Ok(RarToc {
        fingerprint: fp,
        archive: Arc::new(archive),
        is_solid,
        has_encrypted_members,
        solid_segments,
        streams: SolidStreamPool::with_order_grace(MAX_LIVE_RAR_STREAMS, solid_order_grace),
        tree,
        records,
        passwords,
        password_cache,
        resolved_password: Mutex::new(initial_resolved),
        max_dictionary_bytes,
        decode_pool,
        approx_bytes,
    })
}

/// Pluggable RAR (RAR 1.3–5/7) [`ArchiveFormat`] driver for [`anymount_archive::UnpackNode`].
#[derive(Debug, Default, Clone, Copy)]
pub struct RarFormat;

impl RarFormat {
    pub fn new() -> Self {
        Self
    }
}

impl ArchiveFormat for RarFormat {
    fn id(&self) -> &str {
        "rar"
    }

    fn default_suffixes(&self) -> Vec<String> {
        vec![".rar".to_string()]
    }

    fn matches_magic(&self, header: &[u8]) -> bool {
        header.starts_with(&RAR5_MAGIC)
            || header.starts_with(&RAR4_MAGIC)
            || header.starts_with(&RAR14_MAGIC)
    }

    fn options_tag(&self, opts: &ArchiveParseOpts) -> u64 {
        NodeKey::ROOT_SEED
            .derive_bytes(b"rar")
            .derive(opts.duplicate_policy.as_u64())
            .derive(opts.passwords.pool_hash())
            .derive(hash_encoding_tag(opts.encoding))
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
        let encoding = opts.encoding;
        let detector = Arc::clone(&opts.detector);
        let max_dictionary_bytes = opts.memory_limit_bytes;
        let solid_order_grace = opts.solid_order_grace;
        let decode_pool = Arc::clone(&opts.decode_pool);
        let ctx = ctx.clone();

        MaybeAsync::pending(async move {
            let cancel = ctx.cancel.clone();
            let toc = run_cancellable_rar(cancel, move |rars_cancel| {
                parse_rar_toc(
                    input.plan,
                    ctx,
                    rars_cancel,
                    input.size,
                    input.fingerprint,
                    passwords,
                    password_cache,
                    dup_policy,
                    encoding,
                    detector.as_ref(),
                    max_dictionary_bytes,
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

/// Register the `"rar"` format driver into an [`ArchiveRegistry`].
pub fn register_format(registry: &mut ArchiveRegistry) {
    registry.register(RarFormat::new());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    use anymount_core::{BlobExecutor, VfsPath};
    use path_charset::CrossEntropyDetector;
    use rars::{ArchiveVersion, Builder};

    #[test]
    fn solid_rar_toc_drops_and_stops_parked_decoder_thread_without_reference_cycle() {
        let payload: Vec<u8> = (0usize..2_500_000)
            .map(|i| ((i.wrapping_mul(37) ^ (i >> 4)) & 0xFF) as u8)
            .collect();
        let mut builder = Builder::new(ArchiveVersion::Rar50).solid(true).store(false);
        builder
            .add_bytes(b"big.bin".to_vec(), payload.clone(), None, None)
            .expect("add solid RAR entry");
        let bytes = builder.to_bytes().expect("build solid RAR");
        let archive_size = bytes.len() as u64;
        let archive_plan = BlobPlan::from_memory(Bytes::from(bytes));

        let ctx = IoCtx::default();
        let decode_pool = DecodedEntryCache::new(0);
        let toc = Arc::new(
            parse_rar_toc(
                archive_plan.clone(),
                ctx.clone(),
                ReadCancellation::new(),
                archive_size,
                BlobFingerprint {
                    key: NodeKey::ROOT_SEED.derive(0xCA01),
                    size: Some(archive_size),
                    modified: None,
                    changed: None,
                    transform_hash: 0,
                },
                PasswordList::empty(),
                PasswordProbeCache::new(),
                DuplicateEntryPolicy::LastWins,
                CharsetPolicy::Auto,
                &CrossEntropyDetector,
                256 * 1024 * 1024,
                Duration::ZERO,
                Arc::clone(&decode_pool),
                Timestamps::default(),
            )
            .expect("parse solid RAR toc"),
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
        // the bounded 1 MiB channel and stays parked inside `RarToc::streams`.
        let head = futures_lite::future::block_on(BlobExecutor::read_owned(&entry_plan, &ctx, 0, 4096))
            .expect("read head");
        assert_eq!(head.as_ref(), &payload[..4096]);
        assert_eq!(toc.streams.opens(), 1);

        drop(entry_plan);
        drop(toc);

        // With no reference cycle, `RarToc` must drop immediately and wake/exit the thread.
        assert!(
            weak_toc.upgrade().is_none(),
            "RarToc leaked via reference cycle with parked solid decoder thread"
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while weak_archive.upgrade().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            weak_archive.upgrade().is_none(),
            "parked RAR solid decoder thread did not exit and release Arc<RarArchive>"
        );
    }
}
