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
    ArchiveTree, ArchiveTreeBuilder, BlobPlanReadSeek, DecodedEntryCache, DecodedEntryKey,
    DuplicateEntryPolicy, hash_password_tag, slice_bytes, stream_read_window,
};
use anymount_core::{
    AsyncBlobLeaf, BlobFingerprint, BlobPlan, IoCtx, LogicalRange, MaybeAsync, NodeKey, Timestamp,
    Timestamps, VfsError, VfsErrorKind, VfsResult,
};
use sevenz_rust2::{Archive, BlockDecoder, EncoderMethod, NtTime, Password, SIGNATURE_HEADER_SIZE};

const SEVENZ_MAGIC: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];

#[derive(Debug, Clone)]
struct SevenzEntryRecord {
    file_index: usize,
    size: u64,
    has_stream: bool,
    block_index: Option<usize>,
    /// Populated when the entry lives alone in a single unencrypted `COPY` block for zero-copy `subrange`.
    copy_data_offset: Option<u64>,
}

struct SevenzToc {
    fingerprint: BlobFingerprint,
    archive: Arc<Archive>,
    tree: ArchiveTree,
    records: Vec<SevenzEntryRecord>,
    /// Set of `Archive::files` indices still referenced by `tree` (for opportunistic solid caching).
    valid_file_indices: HashSet<usize>,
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
            return MaybeAsync::ready(Ok(BlobPlan::from_memory(Arc::from([]))));
        }

        if let Some(copy_offset) = rec.copy_data_offset {
            return MaybeAsync::ready(
                archive_plan.subrange(LogicalRange::exact(copy_offset, rec.size)),
            );
        }

        let Some(block_index) = rec.block_index else {
            return MaybeAsync::ready(Err(VfsError::corrupt_archive(format!(
                "7z entry {} has stream but no block index",
                entry.path
            ))));
        };

        let leaf = Arc::new(SevenzEntryLeaf {
            archive_plan,
            archive_size,
            toc: self,
            file_index: rec.file_index,
            block_index,
            file_size: rec.size,
        });
        MaybeAsync::ready(Ok(BlobPlan::from_async_leaf(
            leaf,
            LogicalRange::exact(0, rec.size),
        )))
    }
}

/// Async random-access leaf for compressed / solid / encrypted 7z entries.
struct SevenzEntryLeaf {
    archive_plan: BlobPlan,
    archive_size: u64,
    toc: Arc<SevenzToc>,
    file_index: usize,
    block_index: usize,
    file_size: u64,
}

impl AsyncBlobLeaf for SevenzEntryLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 || offset >= self.file_size {
            return MaybeAsync::ready(Ok(Vec::new()));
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
        let target_index = self.file_index;
        let block_index = self.block_index;
        let file_size = self.file_size;
        let ctx = ctx.clone();

        MaybeAsync::pending(async move {
            blocking::unblock(move || {
                ctx.cancel.check()?;
                if let Some(cached) = toc.decode_pool.get(target_key) {
                    return Ok(slice_bytes(&cached, offset, len));
                }

                let mut src = BlobPlanReadSeek::new(archive_plan, ctx.clone(), archive_size);
                let pw = make_password(toc.password.as_deref());
                let max_cache_entry = toc.decode_pool.budget_bytes();
                let solid_prefetch_cap = toc.decode_pool.solid_prefetch_cap() as usize;

                let base_ptr = toc.archive.files.as_ptr() as usize;
                let stride = std::mem::size_of::<sevenz_rust2::ArchiveEntry>().max(1);
                let mut target_slice: Option<Vec<u8>> = None;
                let mut cached_in_block: usize = 0;
                let mut cancelled = false;

                let dec = BlockDecoder::new_with_memory_limit(
                    1,
                    toc.memory_limit_kb,
                    block_index,
                    &toc.archive,
                    &pw,
                    &mut src,
                );
                let res = dec.for_each_entries(&mut |entry, reader| {
                    if ctx.cancel.is_cancelled() {
                        cancelled = true;
                        return Ok(false);
                    }
                    let entry_ptr = entry as *const sevenz_rust2::ArchiveEntry as usize;
                    let idx = entry_ptr.saturating_sub(base_ptr) / stride;
                    let is_target = idx == target_index;

                    if !entry.has_stream || entry.size == 0 {
                        if is_target {
                            target_slice = Some(Vec::new());
                            return Ok(false);
                        }
                        return Ok(true);
                    }

                    let entry_size_usize = usize::try_from(entry.size).unwrap_or(usize::MAX);
                    let entry_key = DecodedEntryKey {
                        fingerprint: toc.fingerprint,
                        entry_index: idx,
                    };

                    if is_target {
                        if entry_size_usize <= max_cache_entry {
                            let mut buf = Vec::with_capacity(entry_size_usize.min(4 << 20));
                            reader.read_to_end(&mut buf)?;
                            let out = slice_bytes(&buf, offset, len);
                            let arc_buf: Arc<[u8]> = Arc::from(buf);
                            cached_in_block = cached_in_block.saturating_add(arc_buf.len());
                            toc.decode_pool.insert(entry_key, arc_buf);
                            target_slice = Some(out);
                            let keep_prefetching = toc.archive.is_solid
                                && solid_prefetch_cap > 0
                                && cached_in_block < solid_prefetch_cap;
                            return Ok(keep_prefetching);
                        }

                        let want = file_size.saturating_sub(offset).min(len as u64) as usize;
                        let out = stream_read_window(reader, offset, want, &ctx).map_err(|e| {
                            sevenz_rust2::Error::Io(e, "7z stream read".into())
                        })?;
                        target_slice = Some(out);
                        return Ok(false);
                    }

                    let should_cache = toc.valid_file_indices.contains(&idx)
                        && entry_size_usize <= max_cache_entry
                        && cached_in_block.saturating_add(entry_size_usize) <= solid_prefetch_cap
                        && toc.decode_pool.get(entry_key).is_none();

                    if should_cache {
                        let mut buf = Vec::with_capacity(entry_size_usize.min(4 << 20));
                        reader.read_to_end(&mut buf)?;
                        let arc_buf: Arc<[u8]> = Arc::from(buf);
                        cached_in_block = cached_in_block.saturating_add(arc_buf.len());
                        toc.decode_pool.insert(entry_key, arc_buf);
                    } else if target_slice.is_some() {
                        return Ok(false);
                    } else {
                        io::copy(reader, &mut io::sink())?;
                    }

                    if target_slice.is_some() && cached_in_block >= solid_prefetch_cap {
                        return Ok(false);
                    }
                    Ok(true)
                });

                if cancelled || ctx.cancel.is_cancelled() {
                    return Err(VfsError::cancelled());
                }
                res.map_err(map_sevenz_err)?;

                target_slice.ok_or_else(|| {
                    VfsError::corrupt_archive(format!(
                        "7z entry index {target_index} missing from block {block_index}"
                    ))
                })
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
    let approx_bytes = tree.approx_bytes() + archive.files.len() * 96 + records.len() * 48;

    Ok(SevenzToc {
        fingerprint: fp,
        archive: Arc::new(archive),
        tree,
        records,
        valid_file_indices,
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
