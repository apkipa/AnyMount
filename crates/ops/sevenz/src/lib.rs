//! Pure-Rust 7z [`ArchiveFormat`] driver powered by `sevenz-rust2` (`Apache-2.0`),
//! supporting LZMA/LZMA2/BZip2/Deflate/PPMd/LZ4/Zstd/BCJ/Delta/AES-256, zero-copy `subrange`
//! for unencrypted single-stream `COPY` blocks, and adaptive solid-block caching via the shared
//! [`DecodedEntryCache`].

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::sync::Arc;

use anymount_archive::{
    ArchiveEntryMeta, ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveRegistry, ArchiveToc,
    ArchiveTree, ArchiveTreeBuilder, BlobPlanReadSeek, ChannelStreamReader, DecodedEntryCache,
    DecodedEntryKey, DuplicateEntryPolicy, SolidStreamPool, SolidStreamSegment, hash_password_tag,
    slice_bytes,
};
use anymount_core::{
    BlobFingerprint, BlobPlan, BlobReader, Bytes, IoCtx, LogicalRange, MaybeAsync, NodeKey,
    Timestamp, Timestamps, VfsError, VfsErrorKind, VfsResult,
};
use sevenz_rust2::{Archive, BlockDecoder, EncoderMethod, NtTime, Password, SIGNATURE_HEADER_SIZE};

const SEVENZ_MAGIC: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
const MAX_LIVE_BLOCK_STREAMS: usize = 8;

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
    /// Block-level live decompression streams keyed by `block_index` (shared across entries in
    /// the same solid block so sequential traversal decodes the block in a single O(B) pass).
    block_streams: SolidStreamPool<ChannelStreamReader>,
    password: Option<Arc<str>>,
    memory_limit_kb: usize,
    decode_pool: Arc<DecodedEntryCache>,
    approx_bytes: usize,
}

impl fmt::Debug for SevenzToc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SevenzToc")
            .field("fingerprint", &self.fingerprint)
            .field("entries", &self.tree.entries.len())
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
///
/// TODO(v0.2/7z): Evaluate `sevenz-turbo` (`default-features = false` + `native-crypto` +
/// `bzip2-permissive` to avoid LGPL/`aws-lc-rs`) as an optional high-speed `lzma-turbo` backend.
struct SevenzEntryReader {
    archive_plan: BlobPlan,
    archive_size: u64,
    toc: Arc<SevenzToc>,
    file_index: usize,
    block_index: usize,
    segment_index: usize,
    file_size: u64,
}

fn open_sevenz_block_stream(
    archive_plan: BlobPlan,
    archive_size: u64,
    toc: Arc<SevenzToc>,
    block_index: usize,
    ctx: &IoCtx,
) -> VfsResult<ChannelStreamReader> {
    ChannelStreamReader::spawn(
        "anymount-7z-block",
        ctx.cancel.clone(),
        move |mut writer, stream_cancel| {
            let stream_ctx = IoCtx::new(stream_cancel);
            let mut src = BlobPlanReadSeek::new(archive_plan, stream_ctx, archive_size);
            let pw = make_password(toc.password.as_deref());

            let dec = BlockDecoder::new_with_memory_limit(
                1,
                toc.memory_limit_kb,
                block_index,
                &toc.archive,
                &pw,
                &mut src,
            );
            let res = dec.for_each_entries(&mut |entry, reader| {
                if writer.is_stopped() {
                    return Ok(false);
                }
                if entry.has_stream && entry.size > 0 {
                    writer.pump_from(reader).map_err(|e| {
                        sevenz_rust2::Error::Io(e, "7z block stream pump".into())
                    })?;
                }
                Ok(!writer.is_stopped())
            });
            if let Err(e) = res {
                let kind = match &e {
                    sevenz_rust2::Error::PasswordRequired
                    | sevenz_rust2::Error::MaybeBadPassword(_) => io::ErrorKind::PermissionDenied,
                    _ => io::ErrorKind::Other,
                };
                writer.send_err(io::Error::new(kind, e.to_string()));
            }
        },
    )
    .map_err(|e| VfsError::new(VfsErrorKind::Io, format!("spawn 7z stream thread failed: {e}")))
}

impl BlobReader for SevenzEntryReader {
    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 || offset >= self.file_size {
            return MaybeAsync::ready(Ok(Bytes::new()));
        }

        let target_key = DecodedEntryKey {
            fingerprint: self.toc.fingerprint,
            entry_index: self.file_index,
        };
        if let Some(cached) = self.toc.decode_pool.get(target_key) {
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
                if let Some(cached) = toc.decode_pool.get(target_key) {
                    return Ok(slice_bytes(&cached, offset, len));
                }

                let segments = &toc.block_segments[block_index];
                toc.block_streams.read_entry_window(
                    block_index as u64,
                    segments,
                    segment_index,
                    offset,
                    len,
                    &toc.decode_pool,
                    toc.fingerprint,
                    &ctx,
                    || {
                        open_sevenz_block_stream(
                            archive_plan.clone(),
                            archive_size,
                            Arc::clone(&toc),
                            block_index,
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

fn entry_timestamps(entry: &sevenz_rust2::ArchiveEntry, fallback: Timestamps) -> Timestamps {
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

fn map_sevenz_err(err: sevenz_rust2::Error) -> VfsError {
    match err {
        sevenz_rust2::Error::PasswordRequired | sevenz_rust2::Error::MaybeBadPassword(_) => {
            VfsError::new(
                VfsErrorKind::PermissionDenied,
                format!("7z password required or incorrect: {err}"),
            )
        }
        sevenz_rust2::Error::Io(ref io_err, _) if io_err.kind() == io::ErrorKind::Interrupted => {
            VfsError::cancelled()
        }
        other => VfsError::corrupt_archive(format!("7z error: {other}")),
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_7z_toc(
    plan: BlobPlan,
    ctx: IoCtx,
    archive_size: u64,
    fp: BlobFingerprint,
    password: Option<Arc<str>>,
    dup_policy: DuplicateEntryPolicy,
    memory_limit_kb: usize,
    decode_pool: Arc<DecodedEntryCache>,
    fallback_ts: Timestamps,
) -> VfsResult<SevenzToc> {
    if archive_size < SIGNATURE_HEADER_SIZE {
        return Err(VfsError::corrupt_archive("file too small to be a 7z archive"));
    }
    ctx.cancel.check()?;

    let mut src = BlobPlanReadSeek::new(plan, ctx.clone(), archive_size);
    let pw = make_password(password.as_deref());
    let archive = Archive::read_with_memory_limit(&mut src, &pw, memory_limit_kb)
        .map_err(map_sevenz_err)?;

    let mut block_stream_counts = vec![0usize; archive.blocks.len()];
    for (file_index, entry) in archive.files.iter().enumerate() {
        if entry.has_stream
            && let Some(Some(bidx)) = archive.stream_map.file_block_index.get(file_index)
            && let Some(cnt) = block_stream_counts.get_mut(*bidx)
        {
            *cnt += 1;
        }
    }

    let mut builder = ArchiveTreeBuilder::new(dup_policy);
    let mut records = Vec::new();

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
        if builder
            .insert_file(&entry.name, rec_idx, entry.size, ts)?
            .is_some()
        {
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
    let valid_file_indices: HashSet<usize> = tree
        .entries
        .values()
        .map(|meta| records[meta.entry_id].file_index)
        .collect();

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
                cacheable: valid_file_indices.contains(&file_index),
            });
            block_offsets[*bidx] = stream_offset.saturating_add(entry.size);
        }
    }
    for rec in &mut records {
        rec.segment_index = file_to_seg.get(rec.file_index).copied().flatten();
    }

    let approx_bytes = tree.approx_bytes() + archive.files.len() * 96 + records.len() * 56;

    Ok(SevenzToc {
        fingerprint: fp,
        archive: Arc::new(archive),
        tree,
        records,
        block_segments,
        block_streams: SolidStreamPool::new(MAX_LIVE_BLOCK_STREAMS),
        password,
        memory_limit_kb,
        decode_pool,
        approx_bytes,
    })
}

fn detect_zero_copy_offset(
    archive: &Archive,
    entry: &sevenz_rust2::ArchiveEntry,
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
            .derive(hash_password_tag(opts.password.as_deref()))
            .as_u64()
    }

    fn parse_toc(
        &self,
        input: ArchiveInput,
        opts: &ArchiveParseOpts,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Arc<dyn ArchiveToc>>> {
        let password = opts.password.clone();
        let dup_policy = opts.duplicate_policy;
        let memory_limit_kb = usize::try_from(opts.memory_limit_bytes.div_ceil(1024))
            .unwrap_or(usize::MAX)
            .max(1024);
        let decode_pool = Arc::clone(&opts.decode_pool);
        let ctx = ctx.clone();

        MaybeAsync::pending(async move {
            let toc = blocking::unblock(move || {
                parse_7z_toc(
                    input.plan,
                    ctx,
                    input.size,
                    input.fingerprint,
                    password,
                    dup_policy,
                    memory_limit_kb,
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
