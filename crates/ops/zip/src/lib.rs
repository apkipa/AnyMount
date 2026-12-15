//! ZIP / ZIP64 / SFX [`ArchiveFormat`] driver powered by `rawzip` + `flate-seek` (`zlib-rs`),
//! supporting Info-ZIP `0x7075` + Bit 11 + `0x5C`-safe legacy filename encoding detection via
//! `path-charset`, zero-copy `subrange` for `STORE`, and reusable live-cursor + sparse seek
//! checkpoint streaming ([`FlateStreamReader`]) for `DEFLATE`.

use std::fmt;
use std::io;
use std::sync::Arc;

use anymount_archive::{
    ArchiveEntryMeta, ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveRegistry, ArchiveToc,
    ArchiveTree, ArchiveTreeBuilder, DecodedEntryCache, FlateKind, FlateStreamReader, SeekIndexKey,
    hash_encoding_tag,
};
use anymount_core::{
    BlobExecutor, BlobFingerprint, BlobPlan, Bytes, IoCtx, LogicalRange, MaybeAsync, NodeKey,
    VfsError, VfsErrorKind, VfsResult,
};
use path_charset::{RawPath, resolve_paths};
use parking_lot::Mutex;
use rawzip::extra_fields::ExtraFieldId;
use rawzip::{
    CompressionMethod, RECOMMENDED_BUFFER_SIZE, ReaderAt, ZipArchive, ZipArchiveEntryWayfinder,
    ZipLocator,
};

const LFH_FIXED_SIZE: usize = 30;
const MAX_CENTRAL_DIR_BYTES: usize = 64 * 1024 * 1024;
const EOCD_SEARCH_TAIL_BYTES: usize = 65_557;
const MAX_PREFETCH_ROUNDS: usize = 8;

/// Parses and CRC32-verifies the Info-ZIP `0x7075` Unicode Path Extra Field payload.
///
/// Format: `version: u8 (== 1) | name_crc32: u32 LE | unicode_name: UTF-8 bytes`.
fn parse_infozip_upath<'a>(raw_name: &[u8], extra_payload: &'a [u8]) -> Option<&'a str> {
    if extra_payload.len() < 5 || extra_payload[0] != 1 {
        return None;
    }
    let expected_crc = u32::from_le_bytes([
        extra_payload[1],
        extra_payload[2],
        extra_payload[3],
        extra_payload[4],
    ]);
    if crc32fast::hash(raw_name) != expected_crc {
        return None;
    }
    std::str::from_utf8(&extra_payload[5..]).ok()
}

#[derive(Debug, Clone)]
struct ZipEntryRecord {
    method: CompressionMethod,
    wayfinder: ZipArchiveEntryWayfinder,
    local_header_offset: u64,
    uncompressed_size: u64,
}

struct ZipToc {
    archive: Mutex<ZipArchive<SparseArchiveBuf>>,
    tree: ArchiveTree,
    records: Vec<ZipEntryRecord>,
    approx_bytes: usize,
    fingerprint: BlobFingerprint,
    decode_pool: Arc<DecodedEntryCache>,
}

impl fmt::Debug for ZipToc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZipToc")
            .field("entries", &self.tree.entries.len())
            .field("approx_bytes", &self.approx_bytes)
            .finish()
    }
}

impl ArchiveToc for ZipToc {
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
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<BlobPlan>> {
        let Some(rec) = self.records.get(entry.entry_id).cloned() else {
            return MaybeAsync::ready(Err(VfsError::not_found(format!(
                "ZIP record missing for {}",
                entry.path
            ))));
        };
        let ctx = ctx.clone();
        MaybeAsync::pending(async move {
            let lfh = BlobExecutor::read_owned(
                &archive_plan,
                &ctx,
                rec.local_header_offset,
                LFH_FIXED_SIZE,
            )
            .await?;
            let (data_offset, data_end) = {
                let mut arch = self.archive.lock();
                arch.get_mut().set_single_chunk(rec.local_header_offset, lfh);
                let res = arch
                    .get_entry(rec.wayfinder)
                    .map(|e| e.compressed_data_range())
                    .map_err(|e| {
                        VfsError::corrupt_archive(format!("invalid ZIP local file header: {e}"))
                    });
                arch.get_mut().clear();
                res?
            };
            let compressed_len = data_end.saturating_sub(data_offset);

            match rec.method {
                CompressionMethod::STORE => {
                    archive_plan.subrange(LogicalRange::exact(data_offset, rec.uncompressed_size))
                }
                CompressionMethod::DEFLATE => {
                    if rec.uncompressed_size == 0 {
                        return Ok(BlobPlan::from_memory(anymount_core::Bytes::new()));
                    }
                    let compressed_plan =
                        archive_plan.subrange(LogicalRange::exact(data_offset, compressed_len))?;
                    let reader = Arc::new(
                        FlateStreamReader::new(
                            compressed_plan,
                            compressed_len,
                            FlateKind::RawDeflate,
                            rec.uncompressed_size,
                        )
                        .with_pooled_seek_index(
                            &self.decode_pool,
                            SeekIndexKey {
                                fingerprint: self.fingerprint,
                                stream_id: data_offset,
                            },
                        ),
                    );
                    Ok(BlobPlan::from_reader(
                        reader,
                        LogicalRange::exact(0, rec.uncompressed_size),
                    ))
                }
                other => Err(VfsError::new(
                    VfsErrorKind::Unsupported,
                    format!(
                        "unsupported ZIP compression method {} ({})",
                        other.as_u16(),
                        other.name().unwrap_or("unknown")
                    ),
                )),
            }
        })
    }
}

/// Sparse prefetched buffer implementing `rawzip::ReaderAt` so `rawzip` works seamlessly
/// over both synchronous and asynchronous `BlobPlan`s without ever blocking an async executor.
struct SparseArchiveBuf {
    archive_size: u64,
    chunks: Vec<(u64, Bytes)>,
    missing: Mutex<Option<(u64, usize)>>,
}

impl SparseArchiveBuf {
    fn new(archive_size: u64) -> Self {
        Self {
            archive_size,
            chunks: Vec::with_capacity(4),
            missing: Mutex::new(None),
        }
    }

    fn insert(&mut self, offset: u64, data: Bytes) {
        if !data.is_empty() {
            self.chunks.push((offset, data));
        }
    }

    fn clear(&mut self) {
        self.chunks.clear();
        self.chunks.shrink_to_fit();
        *self.missing.lock() = None;
    }

    fn set_single_chunk(&mut self, offset: u64, data: Bytes) {
        self.chunks.clear();
        self.chunks.push((offset, data));
        *self.missing.lock() = None;
    }

    fn covers(&self, offset: u64, len: u64) -> bool {
        let Some(end) = offset.checked_add(len) else {
            return false;
        };
        self.chunks.iter().any(|(start, data)| {
            offset >= *start && end <= start.saturating_add(data.len() as u64)
        })
    }

    fn take_missing(&self) -> Option<(u64, usize)> {
        self.missing.lock().take()
    }
}

impl ReaderAt for SparseArchiveBuf {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if buf.is_empty() || offset >= self.archive_size {
            return Ok(0);
        }
        for (start, data) in &self.chunks {
            let end = start.saturating_add(data.len() as u64);
            if offset >= *start && offset < end {
                let rel = (offset - *start) as usize;
                let n = buf.len().min(data.len() - rel);
                buf[..n].copy_from_slice(&data[rel..rel + n]);
                return Ok(n);
            }
        }
        let avail = self.archive_size.saturating_sub(offset);
        let want = (buf.len() as u64).max(64 * 1024).min(avail) as usize;
        *self.missing.lock() = Some((offset, want));
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "sparse archive chunk not yet prefetched",
        ))
    }
}

struct StagedRawEntry {
    raw_name: Vec<u8>,
    utf8_flag: bool,
    upath: Option<String>,
    method: CompressionMethod,
    wayfinder: ZipArchiveEntryWayfinder,
    local_header_offset: u64,
    uncompressed_size: u64,
}

async fn parse_zip_toc(
    input: ArchiveInput,
    opts: ArchiveParseOpts,
    ctx: &IoCtx,
) -> VfsResult<ZipToc> {
    let archive_size = input.size;
    let plan = &input.plan;
    if archive_size < 22 {
        return Err(VfsError::corrupt_archive("file too small to be a ZIP"));
    }

    let mut sparse = SparseArchiveBuf::new(archive_size);
    let tail_len = archive_size.min(EOCD_SEARCH_TAIL_BYTES as u64) as usize;
    let tail_off = archive_size - tail_len as u64;
    let tail = BlobExecutor::read_owned(plan, ctx, tail_off, tail_len).await?;
    sparse.insert(tail_off, tail);

    let mut scratch = vec![0u8; RECOMMENDED_BUFFER_SIZE];
    let locator = ZipLocator::new().max_search_space(EOCD_SEARCH_TAIL_BYTES as u64);

    let (cd_start, cd_end) = {
        let mut located = None;
        for _ in 0..MAX_PREFETCH_ROUNDS {
            let step = match locator.locate_in_reader(&sparse, &mut scratch, archive_size) {
                Ok(archive) => Ok((archive.directory_offset(), archive.eocd_offset())),
                Err((_, err)) => Err((sparse.take_missing(), err.to_string())),
            };
            match step {
                Ok(bounds) => {
                    located = Some(bounds);
                    break;
                }
                Err((Some((miss_off, miss_len)), err_msg)) => {
                    let chunk = BlobExecutor::read_owned(plan, ctx, miss_off, miss_len).await?;
                    if chunk.is_empty() {
                        return Err(VfsError::corrupt_archive(format!(
                            "unexpected EOF while locating ZIP central directory: {err_msg}"
                        )));
                    }
                    sparse.insert(miss_off, chunk);
                }
                Err((None, err_msg)) => {
                    return Err(VfsError::corrupt_archive(format!(
                        "failed to locate ZIP EOCD/ZIP64 directory: {err_msg}"
                    )));
                }
            }
        }
        located.ok_or_else(|| {
            VfsError::corrupt_archive("exceeded prefetch limit locating ZIP central directory")
        })?
    };

    let cd_len_u64 = cd_end.saturating_sub(cd_start);
    if cd_len_u64 > MAX_CENTRAL_DIR_BYTES as u64 || cd_end > archive_size {
        return Err(VfsError::corrupt_archive(
            "ZIP central directory out of bounds or exceeds 64 MiB safety limit",
        ));
    }
    if cd_len_u64 > 0 && !sparse.covers(cd_start, cd_len_u64) {
        let cd_bytes = BlobExecutor::read_owned(plan, ctx, cd_start, cd_len_u64 as usize).await?;
        sparse.insert(cd_start, cd_bytes);
    }

    let mut archive = locator
        .locate_in_reader(sparse, &mut scratch, archive_size)
        .map_err(|(_, e)| VfsError::corrupt_archive(format!("ZIP locate failed: {e}")))?;

    let mut staged: Vec<StagedRawEntry> = Vec::with_capacity(
        usize::try_from(archive.entries_hint())
            .unwrap_or(64)
            .min(65_536),
    );
    {
        let mut iter_buf = vec![0u8; RECOMMENDED_BUFFER_SIZE];
        let mut cd_entries = archive.entries(&mut iter_buf);
        while let Some(entry) = cd_entries.next_entry().map_err(|e| {
            VfsError::corrupt_archive(format!("invalid ZIP central directory entry: {e}"))
        })? {
            let raw_name = entry.file_path().as_ref().to_vec();
            let mut upath = None;
            for (field_id, payload) in entry.extra_fields() {
                if field_id == ExtraFieldId::INFO_ZIP_UNICODE_PATH
                    && let Some(u) = parse_infozip_upath(&raw_name, payload)
                {
                    upath = Some(u.to_string());
                    break;
                }
            }
            staged.push(StagedRawEntry {
                raw_name,
                utf8_flag: entry.flags().is_utf8(),
                upath,
                method: entry.compression_method(),
                wayfinder: entry.wayfinder(),
                local_header_offset: entry.local_header_offset(),
                uncompressed_size: entry.uncompressed_size_hint(),
            });
        }
    }
    archive.get_mut().clear();

    // Decode raw filename bytes BEFORE any `\` -> `/` path splitting (`0x5C` trail-byte safety).
    let raw_descs: Vec<RawPath<'_>> = staged
        .iter()
        .map(|s| RawPath {
            raw_bytes: &s.raw_name,
            hint_utf8: s.utf8_flag,
            override_utf8: s.upath.as_deref(),
        })
        .collect();
    let (decoded_names, _) = resolve_paths(&raw_descs, opts.encoding, opts.detector.as_ref())
        .map_err(|e| VfsError::corrupt_archive(e.to_string()))?;

    let mut builder = ArchiveTreeBuilder::new(opts.duplicate_policy);
    let mut records = Vec::with_capacity(staged.len());
    for (raw_entry, decoded_name) in staged.into_iter().zip(decoded_names) {
        if decoded_name.ends_with('/') || decoded_name.ends_with('\\') {
            builder.insert_dir(&decoded_name)?;
            continue;
        }
        let rec_idx = records.len();
        if builder
            .insert_file(
                &decoded_name,
                rec_idx,
                raw_entry.uncompressed_size,
                input.timestamps,
            )?
            .is_some()
        {
            records.push(ZipEntryRecord {
                method: raw_entry.method,
                wayfinder: raw_entry.wayfinder,
                local_header_offset: raw_entry.local_header_offset,
                uncompressed_size: raw_entry.uncompressed_size,
            });
        }
    }

    let tree = builder.finish();
    let approx_bytes = tree.approx_bytes() + records.len() * 64;
    Ok(ZipToc {
        archive: Mutex::new(archive),
        tree,
        records,
        approx_bytes,
        fingerprint: input.fingerprint,
        decode_pool: opts.decode_pool,
    })
}

/// Pluggable ZIP / ZIP64 / SFX [`ArchiveFormat`] driver for [`anymount_archive::UnpackNode`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ZipFormat;

impl ZipFormat {
    pub fn new() -> Self {
        Self
    }
}

impl ArchiveFormat for ZipFormat {
    fn id(&self) -> &str {
        "zip"
    }

    fn default_suffixes(&self) -> Vec<String> {
        vec![".zip".to_string()]
    }

    fn matches_magic(&self, header: &[u8]) -> bool {
        header.starts_with(b"PK\x03\x04")
            || header.starts_with(b"PK\x05\x06")
            || header.starts_with(b"PK\x07\x08")
    }

    fn can_have_preamble(&self) -> bool {
        true
    }

    fn options_tag(&self, opts: &ArchiveParseOpts) -> u64 {
        NodeKey::ROOT_SEED
            .derive_bytes(b"zip")
            .derive(opts.duplicate_policy.as_u64())
            .derive(hash_encoding_tag(opts.encoding))
            .as_u64()
    }

    fn parse_toc(
        &self,
        input: ArchiveInput,
        opts: &ArchiveParseOpts,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Arc<dyn ArchiveToc>>> {
        let opts = opts.clone();
        let ctx = ctx.clone();
        MaybeAsync::pending(async move {
            let toc = parse_zip_toc(input, opts, &ctx).await?;
            Ok(Arc::new(toc) as Arc<dyn ArchiveToc>)
        })
    }
}

/// Register the `"zip"` format driver into an [`ArchiveRegistry`].
pub fn register_format(registry: &mut ArchiveRegistry) {
    registry.register(ZipFormat::new());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infozip_0x7075_upath_verifies_version_and_crc32() {
        let raw_name = b"Pop Rabbits/\x95\x5c\x8e\x86.png";
        let mut payload = vec![1u8];
        payload.extend_from_slice(&crc32fast::hash(raw_name).to_le_bytes());
        payload.extend_from_slice("Pop Rabbits/表紙_exact.png".as_bytes());
        assert_eq!(
            parse_infozip_upath(raw_name, &payload),
            Some("Pop Rabbits/表紙_exact.png")
        );

        let mut bad_crc = payload.clone();
        bad_crc[1] ^= 0xFF;
        assert_eq!(parse_infozip_upath(raw_name, &bad_crc), None);

        let mut bad_ver = payload;
        bad_ver[0] = 2;
        assert_eq!(parse_infozip_upath(raw_name, &bad_ver), None);
    }
}
