//! Pure-Rust Apache-2.0 RAR (RAR 1.3–5/7, solid, AES) [`ArchiveFormat`] driver powered by
//! `rars`, with `anymount-encoding` `0x5C`-safe legacy filename decoding, zero-copy `subrange`
//! for stored unencrypted members, and single-pass solid batch caching via the shared
//! [`DecodedEntryCache`].

use std::fmt;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::task::Poll;

use anymount_archive::{
    ArchiveEntryMeta, ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveRegistry, ArchiveToc,
    ArchiveTree, ArchiveTreeBuilder, BlobPlanReadSeek, DecodedEntryCache, DecodedEntryKey,
    DuplicateEntryPolicy, hash_encoding_tag, hash_password_tag, slice_bytes, stream_read_window,
};
use anymount_core::{
    AsyncBlobLeaf, BlobFingerprint, BlobPlan, CancelToken, IoCtx, LogicalRange, MaybeAsync,
    NodeKey, Timestamp, Timestamps, VfsError, VfsErrorKind, VfsResult,
};
use anymount_encoding::{EncodingDetector, FilenameEncoding, RawEntryName, resolve_entry_names};
use rars::{
    Archive as RarArchive, ArchiveReadOptions, ArchiveReader, Error as RarError,
    ErrorKind as RarErrorKind, ReadCancellation,
};

const RAR4_MAGIC: [u8; 7] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x00];
const RAR5_MAGIC: [u8; 8] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00];
const RAR14_MAGIC: [u8; 4] = *b"RE~^";
const DEFAULT_MAX_HEADER_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
struct RarEntryRecord {
    member_index: usize,
    unpacked_size: u64,
    /// Populated when unencrypted, stored without compression, non-split, and packed range matches
    /// `unpacked_size` for zero-copy `BlobPlan::subrange`.
    stored_data_offset: Option<u64>,
}

struct RarToc {
    fingerprint: BlobFingerprint,
    archive: Arc<RarArchive>,
    is_solid: bool,
    /// Archive-order list of `(member_index, unpacked_size)` for compressed payload members.
    compressed_members: Vec<(usize, u64)>,
    tree: ArchiveTree,
    records: Vec<RarEntryRecord>,
    password: Option<Arc<[u8]>>,
    max_dictionary_bytes: u64,
    decode_pool: Arc<DecodedEntryCache>,
    approx_bytes: usize,
}

impl fmt::Debug for RarToc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RarToc")
            .field("fingerprint", &self.fingerprint)
            .field("entries", &self.tree.entries.len())
            .field("is_solid", &self.is_solid)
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
            return MaybeAsync::ready(Ok(BlobPlan::from_memory(Arc::from([]))));
        }

        if let Some(stored_offset) = rec.stored_data_offset {
            return MaybeAsync::ready(
                archive_plan.subrange(LogicalRange::exact(stored_offset, rec.unpacked_size)),
            );
        }

        let leaf = Arc::new(RarEntryLeaf {
            toc: self,
            member_index: rec.member_index,
            file_size: rec.unpacked_size,
        });
        MaybeAsync::ready(Ok(BlobPlan::from_async_leaf(
            leaf,
            LogicalRange::exact(0, rec.unpacked_size),
        )))
    }
}

/// Async random-access leaf for compressed / solid / encrypted RAR entries.
struct RarEntryLeaf {
    toc: Arc<RarToc>,
    member_index: usize,
    file_size: u64,
}

impl AsyncBlobLeaf for RarEntryLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 || offset >= self.file_size {
            return MaybeAsync::ready(Ok(Vec::new()));
        }

        let target_key = DecodedEntryKey {
            fingerprint: self.toc.fingerprint,
            entry_index: self.member_index,
        };
        if let Some(cached) = self.toc.decode_pool.get(target_key) {
            return MaybeAsync::ready(Ok(slice_bytes(&cached, offset, len)));
        }

        let toc = Arc::clone(&self.toc);
        let target_index = self.member_index;
        let file_size = self.file_size;
        let ctx = ctx.clone();

        MaybeAsync::pending(async move {
            let cancel = ctx.cancel.clone();
            run_cancellable_rar(cancel, move |rars_cancel| {
                ctx.cancel.check()?;
                if let Some(cached) = toc.decode_pool.get(target_key) {
                    return Ok(slice_bytes(&cached, offset, len));
                }

                let max_cache_entry = toc.decode_pool.budget_bytes() as u64;
                if file_size > max_cache_entry {
                    let mut opts =
                        ArchiveReadOptions::with_optional_password(toc.password.as_deref())
                            .with_cancellation(&rars_cancel);
                    opts.rar50_dictionary_size_limit = Some(toc.max_dictionary_bytes);
                    let mut reader = toc
                        .archive
                        .open_member(target_index, opts)
                        .map_err(|e| {
                            if ctx.cancel.is_cancelled() {
                                VfsError::cancelled()
                            } else {
                                map_rar_err(e)
                            }
                        })?;
                    let want = file_size.saturating_sub(offset).min(len as u64) as usize;
                    return stream_read_window(&mut reader, offset, want, &ctx).map_err(|e| {
                        if e.kind() == io::ErrorKind::Interrupted {
                            VfsError::cancelled()
                        } else {
                            VfsError::corrupt_archive(format!("RAR stream read failed: {e}"))
                        }
                    });
                }

                let mut opts = ArchiveReadOptions::with_optional_password(toc.password.as_deref())
                    .with_cancellation(&rars_cancel);
                opts.rar50_dictionary_size_limit = Some(toc.max_dictionary_bytes);

                let batch_indices = if toc.is_solid {
                    plan_solid_batch(&toc, target_index, file_size)
                } else {
                    vec![target_index]
                };

                let results = toc
                    .archive
                    .read_members_at_with_options(&batch_indices, opts)
                    .map_err(|e| {
                        if ctx.cancel.is_cancelled() {
                            VfsError::cancelled()
                        } else {
                            map_rar_err(e)
                        }
                    })?;

                ctx.cancel.check()?;

                let mut target_slice: Option<Vec<u8>> = None;
                for (idx, maybe_bytes) in batch_indices.into_iter().zip(results) {
                    let Some(bytes) = maybe_bytes else {
                        continue;
                    };
                    if idx == target_index {
                        target_slice = Some(slice_bytes(&bytes, offset, len));
                    }
                    let key = DecodedEntryKey {
                        fingerprint: toc.fingerprint,
                        entry_index: idx,
                    };
                    toc.decode_pool.insert(key, Arc::from(bytes));
                }

                target_slice.ok_or_else(|| {
                    VfsError::corrupt_archive(format!(
                        "RAR member index {target_index} produced no payload"
                    ))
                })
            })
            .await
        })
    }
}

fn plan_solid_batch(toc: &RarToc, target_index: usize, target_size: u64) -> Vec<usize> {
    let solid_cap = toc.decode_pool.solid_prefetch_cap();
    if solid_cap <= target_size {
        return vec![target_index];
    }

    let mut indices = Vec::new();
    let mut budget_used = target_size;
    let mut included_target = false;

    for &(idx, size) in &toc.compressed_members {
        if idx == target_index {
            indices.push(idx);
            included_target = true;
            continue;
        }
        let key = DecodedEntryKey {
            fingerprint: toc.fingerprint,
            entry_index: idx,
        };
        if toc.decode_pool.get(key).is_some() {
            continue;
        }
        if budget_used.saturating_add(size) <= solid_cap {
            indices.push(idx);
            budget_used = budget_used.saturating_add(size);
        } else if included_target {
            break;
        }
    }

    if !included_target {
        indices.push(target_index);
    }
    indices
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
    password: Option<Arc<[u8]>>,
    dup_policy: DuplicateEntryPolicy,
    encoding_policy: FilenameEncoding,
    detector: &dyn EncodingDetector,
    max_dictionary_bytes: u64,
    decode_pool: Arc<DecodedEntryCache>,
    fallback_ts: Timestamps,
) -> VfsResult<RarToc> {
    if archive_size < 7 {
        return Err(VfsError::corrupt_archive("file too small to be a RAR archive"));
    }
    ctx.cancel.check()?;

    // Clean `IoCtx::default()` so the cached `rars::Archive` is never poisoned by an earlier
    // request's `CancelToken`; per-request cancellation uses `rars::ReadCancellation`.
    let reader = BlobPlanReadSeek::new(plan, IoCtx::default(), archive_size);
    let opts = ArchiveReadOptions::with_optional_password(password.as_deref())
        .with_cancellation(&rars_cancel)
        .with_max_header_bytes(DEFAULT_MAX_HEADER_BYTES);
    let archive = ArchiveReader::read_reader_with_options(reader, opts).map_err(|e| {
        if ctx.cancel.is_cancelled() {
            VfsError::cancelled()
        } else {
            map_rar_err(e)
        }
    })?;
    let is_solid = archive.is_solid();

    let mut staged = Vec::new();
    for (member_index, mref) in archive.member_refs().enumerate() {
        let owned = mref.to_owned();
        if owned.meta.is_split_before || owned.meta.is_split_after {
            return Err(VfsError::new(
                VfsErrorKind::Unsupported,
                "split multi-volume RAR archives are not yet supported",
            ));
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
            has_payload: owned.meta.has_payload(),
            unpacked_size: owned.meta.unpacked_size,
            stored_data_offset,
            timestamps: rar_time_to_timestamps(owned.meta.modification_time(), fallback_ts),
        });
    }

    // Decode legacy non-Unicode RAR filenames BEFORE any `\` -> `/` path splitting.
    let raw_descs: Vec<RawEntryName<'_>> = staged
        .iter()
        .map(|s| RawEntryName {
            raw_bytes: &s.raw_name,
            utf8_flag: s.name_is_unicode,
            unicode_path_extra: None,
        })
        .collect();
    let (decoded_names, _) = resolve_entry_names(&raw_descs, encoding_policy, detector)?;

    let mut builder = ArchiveTreeBuilder::new(dup_policy);
    let mut records = Vec::new();

    for (member, decoded_name) in staged.into_iter().zip(decoded_names) {
        if member.is_redirection && !member.has_payload {
            continue;
        }
        if member.is_directory || decoded_name.ends_with('/') || decoded_name.ends_with('\\') {
            builder.insert_dir(&decoded_name)?;
            continue;
        }
        let rec_idx = records.len();
        if builder
            .insert_file(&decoded_name, rec_idx, member.unpacked_size, member.timestamps)?
            .is_some()
        {
            records.push(RarEntryRecord {
                member_index: member.member_index,
                unpacked_size: member.unpacked_size,
                stored_data_offset: member.stored_data_offset,
            });
        }
    }

    let tree = builder.finish();
    let mut compressed_members: Vec<(usize, u64)> = tree
        .entries
        .values()
        .filter_map(|meta| {
            let rec = &records[meta.entry_id];
            if rec.unpacked_size > 0 && rec.stored_data_offset.is_none() {
                Some((rec.member_index, rec.unpacked_size))
            } else {
                None
            }
        })
        .collect();
    compressed_members.sort_unstable_by_key(|&(idx, _)| idx);

    let approx_bytes = tree.approx_bytes() + records.len() * 48 + 512;
    Ok(RarToc {
        fingerprint: fp,
        archive: Arc::new(archive),
        is_solid,
        compressed_members,
        tree,
        records,
        password,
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
            .derive(hash_password_tag(opts.password.as_deref()))
            .derive(hash_encoding_tag(opts.encoding))
            .as_u64()
    }

    fn parse_toc(
        &self,
        input: ArchiveInput,
        opts: &ArchiveParseOpts,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Arc<dyn ArchiveToc>>> {
        let password = opts
            .password
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| Arc::<[u8]>::from(s.as_bytes()));
        let dup_policy = opts.duplicate_policy;
        let encoding = opts.encoding;
        let detector = Arc::clone(&opts.detector);
        let max_dictionary_bytes = opts.memory_limit_bytes;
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
                    password,
                    dup_policy,
                    encoding,
                    detector.as_ref(),
                    max_dictionary_bytes,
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
