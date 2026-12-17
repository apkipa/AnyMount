//! Layer 1 Unity AssetBundle (`UnityFS\0`) driver (`format = "unityfs"`).
//!
//! Directly parses UnityFS v6/v7/v8 headers & block/directory tables (avoiding upstream
//! `rabex 0.3.3`'s extra 1-byte `read_bool()` bug on UnityFS v6 / 2018–2019 bundles), while
//! delegating UnityCN-encrypted bundles to `rabex`'s `BundleFileReader` + `PasswordList`:
//! - Uncompressed entries -> zero-copy `BlobPlan::subrange` directly into the bundle blob.
//! - Unencrypted None / LZ4 / LZ4HC storage blocks -> O(log B) block-indexed random-access
//!   [`UnityFsBlockReader`] with a single-block hot cache (zero full-bundle decompression).
//! - Unencrypted LZMA blocks -> decoded on demand via `lzma-rs` and cached in [`DecodedEntryCache`].
//! - UnityCN-encrypted blocks -> decoded via `rabex::BundleFileReader` using `PasswordList` +
//!   `PasswordProbeCache`.

use std::fmt;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;

use anymount_archive::{
    ArchiveEntryMeta, ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveToc, ArchiveTree,
    ArchiveTreeBuilder, BlobPlanReadSeek, DecodedEntryCache, DecodedEntryKey, ends_with_suffix,
    probe_password_pool,
};
use anymount_core::{
    BlobFingerprint, BlobPlan, BlobReader, Bytes, IoCtx, LogicalRange, MaybeAsync, NodeKey,
    ReadIntoOut, VfsError, VfsErrorKind, VfsResult,
};
use parking_lot::Mutex;
use rabex::files::bundlefile::{BundleFileReader, ExtractionConfig, FallbackUnityVersion};

use crate::{PatchedReadSeek, normalize_unity_version_same_len, read_exact_from_plan};

const DOMAIN_UNITYFS_FORMAT: u64 = 0x554E_4954_5946_5331; // "UNITYFS1"
const MAX_SINGLE_BLOCK_BYTES: usize = 64 * 1024 * 1024;
const MAX_BLOCKS_INFO_BYTES: usize = 32 * 1024 * 1024;
const BLOCK_COMPRESSION_MASK: u32 = 0x3F;
const BLOCKS_INFO_AT_END_FLAG: u32 = 0x80;
const BLOCK_INFO_NEED_PADDING_AT_START_FLAG: u32 = 0x200;
const ARCHIVE_UNITYCN_NEW_FLAG: u32 = 0x400;
const ARCHIVE_UNITYCN_OLD_FLAG: u32 = 0x200;
const BLOCK_ENCRYPTED_FLAG: u32 = 0x100;
/// UnityFS `DirectoryInfo.flags` bit marking an inner entry as a Unity `SerializedFile`.
const NODE_FLAG_SERIALIZED_FILE: u32 = 0x4;

/// Returns `true` when UnityFS `DirectoryInfo` explicitly marks this entry as a `SerializedFile`
/// (excluding raw streamed resource companions `.resS` / `.resource` even if a third-party packer
/// mistakenly set the flag bit).
#[inline]
fn is_serialized_file_node(path: &str, flags: u32) -> bool {
    (flags & NODE_FLAG_SERIALIZED_FILE) != 0
        && !ends_with_suffix(path, ".resS", false)
        && !ends_with_suffix(path, ".resource", false)
}

/// Layer 1 UnityFS AssetBundle container format (`"unityfs"`).
#[derive(Debug, Clone, Copy, Default)]
pub struct UnityFsFormat;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockCompression {
    None,
    Lzma,
    Lz4,
    Unsupported(u32),
}

impl BlockCompression {
    fn from_flags(flags: u32) -> Self {
        match flags & BLOCK_COMPRESSION_MASK {
            0 => Self::None,
            1 => Self::Lzma,
            2 | 3 => Self::Lz4, // LZ4 & LZ4HC share identical block decompression format
            other => Self::Unsupported(other),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BlockSpan {
    stored_offset: u64,
    compressed_size: u32,
    uncompressed_offset: u64,
    uncompressed_size: u32,
    compression: BlockCompression,
    encrypted: bool,
}

impl BlockSpan {
    #[inline]
    fn uncompressed_end(&self) -> u64 {
        self.uncompressed_offset + self.uncompressed_size as u64
    }
}

#[derive(Debug, Clone)]
struct UnityFsEntry {
    raw_path: String,
    offset: u64,
    size: u64,
}

struct UnityFsToc {
    tree: ArchiveTree,
    data_offset: u64,
    blocks: Arc<[BlockSpan]>,
    entries: Vec<UnityFsEntry>,
    unitycn_key: Option<[u8; 16]>,
    fingerprint: BlobFingerprint,
    memory_limit_bytes: u64,
    decode_pool: Arc<DecodedEntryCache>,
}

impl fmt::Debug for UnityFsToc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnityFsToc")
            .field("entries", &self.entries.len())
            .field("blocks", &self.blocks.len())
            .field("has_unitycn_key", &self.unitycn_key.is_some())
            .finish()
    }
}

fn parse_unitycn_key(raw: &str) -> Option<[u8; 16]> {
    let s = raw.trim();
    let hex_s = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    if hex_s.len() == 32 && hex_s.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = [0u8; 16];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&hex_s[i * 2..i * 2 + 2], 16).ok()?;
        }
        return Some(out);
    }
    if s.len() == 16 {
        return s.as_bytes().try_into().ok();
    }
    None
}

fn read_be_u16<R: Read>(r: &mut R) -> VfsResult<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)
        .map_err(|e| VfsError::corrupt_archive(format!("UnityFS EOF: {e}")))?;
    Ok(u16::from_be_bytes(b))
}

fn read_be_u32<R: Read>(r: &mut R) -> VfsResult<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)
        .map_err(|e| VfsError::corrupt_archive(format!("UnityFS EOF: {e}")))?;
    Ok(u32::from_be_bytes(b))
}

fn read_be_i32<R: Read>(r: &mut R) -> VfsResult<i32> {
    Ok(read_be_u32(r)? as i32)
}

fn read_be_i64<R: Read>(r: &mut R) -> VfsResult<i64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)
        .map_err(|e| VfsError::corrupt_archive(format!("UnityFS EOF: {e}")))?;
    Ok(i64::from_be_bytes(b))
}

fn read_cstr<R: Read>(r: &mut R, max_len: usize) -> VfsResult<String> {
    let mut buf = Vec::with_capacity(32);
    let mut b = [0u8; 1];
    loop {
        r.read_exact(&mut b)
            .map_err(|e| VfsError::corrupt_archive(format!("UnityFS cstr EOF: {e}")))?;
        if b[0] == 0 {
            break;
        }
        buf.push(b[0]);
        if buf.len() > max_len {
            return Err(VfsError::corrupt_archive("UnityFS cstr exceeds limit"));
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn parse_unity_semver(rev: &str) -> Option<(u32, u32, u32)> {
    let mut nums = [0u32; 3];
    for (idx, part) in rev.split('.').take(3).enumerate() {
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        nums[idx] = digits.parse().ok()?;
    }
    Some((nums[0], nums[1], nums[2]))
}

fn is_new_unity_archive_flags(version: u32, unity_revision: &str) -> bool {
    if let Some((maj, min, patch)) = parse_unity_semver(unity_revision)
        && maj > 0
    {
        return !((maj < 2020)
            || (maj == 2020 && (min < 3 || (min == 3 && patch < 34)))
            || (maj == 2021 && (min < 3 || (min == 3 && patch < 2)))
            || (maj == 2022 && (min == 0 || (min == 1 && patch < 1))));
    }
    version >= 7
}

fn decompress_raw_block(
    compression: BlockCompression,
    compressed: &[u8],
    uncompressed_size: usize,
    max_uncompressed_bytes: usize,
) -> VfsResult<Vec<u8>> {
    if uncompressed_size > max_uncompressed_bytes {
        return Err(VfsError::new(
            VfsErrorKind::OutOfSpace,
            format!(
                "UnityFS block uncompressed size {uncompressed_size} exceeds limit ({max_uncompressed_bytes} B)"
            ),
        ));
    }
    match compression {
        BlockCompression::None => Ok(compressed.to_vec()),
        BlockCompression::Lz4 => lz4_flex::block::decompress(compressed, uncompressed_size)
            .map_err(|e| VfsError::corrupt_archive(format!("UnityFS LZ4 decompress failed: {e}"))),
        BlockCompression::Lzma => {
            // UnityFS LZMA streams omit the 8-byte uncompressed size field after the 5-byte props.
            // Reconstruct standard 13-byte LZMA header (`props[5] + uncomp_size_le[8]`).
            if compressed.len() < 5 {
                return Err(VfsError::corrupt_archive("UnityFS LZMA block too short"));
            }
            let mut out = Vec::with_capacity(uncompressed_size);
            let mut lzma_stream = Vec::with_capacity(compressed.len() + 8);
            lzma_stream.extend_from_slice(&compressed[..5]);
            lzma_stream.extend_from_slice(&(uncompressed_size as u64).to_le_bytes());
            lzma_stream.extend_from_slice(&compressed[5..]);
            let mut full_src = Cursor::new(&lzma_stream);
            lzma_rs::lzma_decompress(&mut full_src, &mut out).map_err(|e| {
                VfsError::corrupt_archive(format!("UnityFS LZMA decompress failed: {e}"))
            })?;
            Ok(out)
        }
        BlockCompression::Unsupported(id) => Err(VfsError::corrupt_archive(format!(
            "unsupported UnityFS compression type {id}"
        ))),
    }
}

fn align_reader<R: Seek>(r: &mut R, align: u64) -> VfsResult<()> {
    let pos = r
        .stream_position()
        .map_err(|e| VfsError::corrupt_archive(format!("UnityFS seek failed: {e}")))?;
    let rem = pos % align;
    if rem != 0 {
        r.seek(SeekFrom::Current((align - rem) as i64))
            .map_err(|e| VfsError::corrupt_archive(format!("UnityFS align failed: {e}")))?;
    }
    Ok(())
}

type ParsedBundleMeta = (u64, Vec<BlockSpan>, Vec<(String, u64, u64, u32)>);

/// Directly parses standard unencrypted UnityFS v6/v7/v8 bundles (returning `PermissionDenied`
/// if UnityCN archive encryption flags are set so the caller falls back to `rabex` + key pool).
fn parse_standard_unityfs<R: Read + Seek>(r: &mut R) -> VfsResult<ParsedBundleMeta> {
    let sig = read_cstr(r, 32)?;
    if sig != "UnityFS" {
        return Err(VfsError::corrupt_archive(format!(
            "expected UnityFS signature, got '{sig}'"
        )));
    }
    let version = read_be_u32(r)?;
    let _unity_version = read_cstr(r, 64)?;
    let unity_revision = read_cstr(r, 64)?;
    let _total_size = read_be_i64(r)?;
    let comp_info_size = read_be_u32(r)? as usize;
    let uncomp_info_size = read_be_u32(r)? as usize;
    let flags = read_be_u32(r)?;

    let new_flags = is_new_unity_archive_flags(version, &unity_revision);
    let is_encrypted = if new_flags {
        (flags & ARCHIVE_UNITYCN_NEW_FLAG) != 0
    } else {
        (flags & ARCHIVE_UNITYCN_OLD_FLAG) != 0
    };
    if is_encrypted {
        return Err(VfsError::new(
            VfsErrorKind::PermissionDenied,
            "UnityFS bundle uses UnityCN encryption",
        ));
    }

    if comp_info_size > MAX_BLOCKS_INFO_BYTES || uncomp_info_size > MAX_BLOCKS_INFO_BYTES {
        return Err(VfsError::corrupt_archive(
            "UnityFS blocks_info exceeds 32 MiB safety cap",
        ));
    }

    // UnityFS v7+ aligns header to 16 bytes before blocks_info (or before data when info is at EOF).
    // Unity 2019.4.x v6 bundles occasionally set alignment too; try exact spec first.
    if version >= 7 {
        align_reader(r, 16)?;
    }

    let info_comp = BlockCompression::from_flags(flags);
    let blocks_info_bytes = if (flags & BLOCKS_INFO_AT_END_FLAG) != 0 {
        let data_pos = r
            .stream_position()
            .map_err(|e| VfsError::corrupt_archive(format!("UnityFS pos failed: {e}")))?;
        r.seek(SeekFrom::End(-(comp_info_size as i64)))
            .map_err(|e| VfsError::corrupt_archive(format!("UnityFS EOF seek failed: {e}")))?;
        let mut comp_buf = vec![0u8; comp_info_size];
        r.read_exact(&mut comp_buf)
            .map_err(|e| VfsError::corrupt_archive(format!("UnityFS blocks_info read failed: {e}")))?;
        r.seek(SeekFrom::Start(data_pos))
            .map_err(|e| VfsError::corrupt_archive(format!("UnityFS seek back failed: {e}")))?;
        decompress_raw_block(info_comp, &comp_buf, uncomp_info_size, MAX_BLOCKS_INFO_BYTES)?
    } else {
        let mut comp_buf = vec![0u8; comp_info_size];
        r.read_exact(&mut comp_buf)
            .map_err(|e| VfsError::corrupt_archive(format!("UnityFS blocks_info read failed: {e}")))?;
        let dec =
            decompress_raw_block(info_comp, &comp_buf, uncomp_info_size, MAX_BLOCKS_INFO_BYTES)?;
        if new_flags && (flags & BLOCK_INFO_NEED_PADDING_AT_START_FLAG) != 0 {
            align_reader(r, 16)?;
        }
        dec
    };

    let data_offset = r
        .stream_position()
        .map_err(|e| VfsError::corrupt_archive(format!("UnityFS data_offset failed: {e}")))?;

    let mut cur = Cursor::new(blocks_info_bytes.as_slice());
    // 16-byte uncompressed data MD4/hash
    let mut hash_buf = [0u8; 16];
    cur.read_exact(&mut hash_buf)
        .map_err(|e| VfsError::corrupt_archive(format!("UnityFS blocks_info hash EOF: {e}")))?;

    let block_count = read_be_i32(&mut cur)?;
    if !(0..=1_000_000).contains(&block_count) {
        return Err(VfsError::corrupt_archive(format!(
            "invalid UnityFS block_count {block_count}"
        )));
    }
    let mut stored_off = 0u64;
    let mut uncomp_off = 0u64;
    let mut blocks = Vec::with_capacity(block_count as usize);
    for _ in 0..block_count {
        let uncomp_sz = read_be_u32(&mut cur)?;
        let comp_sz = read_be_u32(&mut cur)?;
        let bflags = read_be_u16(&mut cur)? as u32;
        blocks.push(BlockSpan {
            stored_offset: stored_off,
            compressed_size: comp_sz,
            uncompressed_offset: uncomp_off,
            uncompressed_size: uncomp_sz,
            compression: BlockCompression::from_flags(bflags),
            encrypted: (bflags & BLOCK_ENCRYPTED_FLAG) != 0,
        });
        stored_off = stored_off.saturating_add(comp_sz as u64);
        uncomp_off = uncomp_off.saturating_add(uncomp_sz as u64);
    }

    let node_count = read_be_i32(&mut cur)?;
    if !(0..=1_000_000).contains(&node_count) {
        return Err(VfsError::corrupt_archive(format!(
            "invalid UnityFS directory node_count {node_count}"
        )));
    }
    let mut files = Vec::with_capacity(node_count as usize);
    for _ in 0..node_count {
        let offset = read_be_i64(&mut cur)?;
        let size = read_be_i64(&mut cur)?;
        let nflags = read_be_u32(&mut cur)?;
        let path = read_cstr(&mut cur, 4096)?;
        if offset >= 0 && size >= 0 {
            files.push((path, offset as u64, size as u64, nflags));
        }
    }

    Ok((data_offset, blocks, files))
}

fn find_unityfs_revision_patch<R: Read + Seek>(reader: &mut R) -> Option<(u64, Vec<u8>)> {
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut hdr = [0u8; 128];
    let mut got = 0usize;
    while got < hdr.len() {
        let n = reader.read(&mut hdr[got..]).ok()?;
        if n == 0 {
            break;
        }
        got += n;
    }
    // Header layout: "UnityFS\0" (8B) + version (4B) + player_ver\0 + engine_revision\0
    if got < 16 || &hdr[..8] != b"UnityFS\0" {
        return None;
    }
    let player_nul = hdr[12..got].iter().position(|&b| b == 0)?;
    let rev_off = 12 + player_nul + 1;
    if rev_off >= got {
        return None;
    }
    let rev_nul = hdr[rev_off..got].iter().position(|&b| b == 0)?;
    let raw_rev = &hdr[rev_off..rev_off + rev_nul];
    let patched = normalize_unity_version_same_len(raw_rev)?;
    if patched == raw_rev {
        return None;
    }
    Some((rev_off as u64, patched))
}

fn open_rabex_encrypted<R: Read + Seek>(
    mut make_reader: impl FnMut() -> R,
    unitycn_key: [u8; 16],
) -> Result<BundleFileReader<PatchedReadSeek<R>>, std::io::Error> {
    let err = match BundleFileReader::from_reader(
        PatchedReadSeek::passthrough(make_reader()),
        &ExtractionConfig::new(Some(unitycn_key), FallbackUnityVersion::Error),
    ) {
        Ok(r) => return Ok(r),
        Err(e) => e,
    };
    if err.to_string().contains("no unity version information")
        && let Ok(r) = BundleFileReader::from_reader(
            PatchedReadSeek::passthrough(make_reader()),
            &ExtractionConfig::new(Some(unitycn_key), FallbackUnityVersion::Current),
        )
    {
        return Ok(r);
    }
    if err.to_string().contains("invalid signature") {
        let mut probe_r = make_reader();
        if let Some((off, patch)) = find_unityfs_revision_patch(&mut probe_r)
            && let Ok(r) = BundleFileReader::from_reader(
                PatchedReadSeek::new(make_reader(), off, patch),
                &ExtractionConfig::new(Some(unitycn_key), FallbackUnityVersion::Error),
            )
        {
            return Ok(r);
        }
    }
    Err(err)
}

fn classify_rabex_err(err: std::io::Error) -> VfsError {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("encrypt")
        || lower.contains("unitycn")
        || lower.contains("decrypt")
        || lower.contains("key")
    {
        VfsError::new(
            VfsErrorKind::PermissionDenied,
            format!("UnityFS bundle requires a valid UnityCN key: {msg}"),
        )
    } else {
        VfsError::corrupt_archive(format!("failed to parse UnityFS bundle: {msg}"))
    }
}

fn find_block_range(blocks: &[BlockSpan], start: u64, len: u64) -> Option<(usize, usize)> {
    if blocks.is_empty() || len == 0 {
        return None;
    }
    let end = start.checked_add(len)?;
    let first = blocks.partition_point(|b| b.uncompressed_end() <= start);
    if first >= blocks.len() || blocks[first].uncompressed_offset > start {
        return None;
    }
    let last = blocks.partition_point(|b| b.uncompressed_end() < end);
    if last >= blocks.len() {
        return None;
    }
    Some((first, last))
}

struct UnityFsBlockReader {
    archive_plan: BlobPlan,
    data_offset: u64,
    blocks: Arc<[BlockSpan]>,
    entry_offset: u64,
    entry_size: u64,
    hot_block: Mutex<Option<(usize, Bytes)>>,
}

impl UnityFsBlockReader {
    fn decode_block(&self, block_idx: usize, ctx: &IoCtx) -> VfsResult<Bytes> {
        {
            let guard = self.hot_block.lock();
            if let Some((idx, ref data)) = *guard
                && idx == block_idx
            {
                return Ok(data.clone());
            }
        }
        ctx.cancel.check()?;
        let blk = self.blocks[block_idx];
        if blk.compressed_size as usize > MAX_SINGLE_BLOCK_BYTES
            || blk.uncompressed_size as usize > MAX_SINGLE_BLOCK_BYTES
        {
            return Err(VfsError::corrupt_archive(format!(
                "UnityFS chunk block ({} -> {} B) exceeds 64 MiB cap",
                blk.compressed_size, blk.uncompressed_size
            )));
        }
        let phys_off = self.data_offset.saturating_add(blk.stored_offset);
        let raw = read_exact_from_plan(
            &self.archive_plan,
            ctx,
            phys_off,
            blk.compressed_size as usize,
            "UnityFS block",
        )?;
        let decoded = Bytes::from(decompress_raw_block(
            blk.compression,
            &raw,
            blk.uncompressed_size as usize,
            MAX_SINGLE_BLOCK_BYTES,
        )?);
        *self.hot_block.lock() = Some((block_idx, decoded.clone()));
        Ok(decoded)
    }

    fn read_range_sync(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
        ctx.cancel.check()?;
        if dst.is_empty() || offset >= self.entry_size {
            return Ok(0);
        }
        let want = ((self.entry_size - offset) as usize).min(dst.len());
        let stream_start = self.entry_offset.saturating_add(offset);
        let Some((first_blk, last_blk)) = find_block_range(&self.blocks, stream_start, want as u64)
        else {
            return Err(VfsError::corrupt_archive(
                "UnityFS entry range falls outside storage blocks",
            ));
        };

        let mut written = 0usize;
        for blk_idx in first_blk..=last_blk {
            ctx.cancel.check()?;
            let blk = self.blocks[blk_idx];
            let data = self.decode_block(blk_idx, ctx)?;
            let cur_stream = stream_start + written as u64;
            let in_blk = (cur_stream - blk.uncompressed_offset) as usize;
            let avail = data.len().saturating_sub(in_blk);
            let take = avail.min(want - written);
            if take == 0 {
                break;
            }
            dst[written..written + take].copy_from_slice(&data[in_blk..in_blk + take]);
            written += take;
            if written >= want {
                break;
            }
        }
        Ok(written)
    }
}

impl BlobReader for UnityFsBlockReader {
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        let n = self.read_range_sync(ctx, offset, dst)?;
        Ok(ReadIntoOut::Filled(n))
    }

    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 || offset >= self.entry_size {
            return MaybeAsync::ready(Ok(Bytes::new()));
        }
        let want = ((self.entry_size - offset) as usize).min(len);
        let stream_start = self.entry_offset.saturating_add(offset);
        if let Some((first_blk, last_blk)) =
            find_block_range(&self.blocks, stream_start, want as u64)
            && first_blk == last_blk
        {
            let guard = self.hot_block.lock();
            if let Some((idx, ref data)) = *guard
                && idx == first_blk
            {
                let in_blk = (stream_start - self.blocks[first_blk].uncompressed_offset) as usize;
                let end = (in_blk + want).min(data.len());
                return MaybeAsync::ready(Ok(data.slice(in_blk..end)));
            }
        }

        let mut buf = vec![0u8; want];
        let res = self.read_range_sync(ctx, offset, &mut buf).map(|n| {
            buf.truncate(n);
            Bytes::from(buf)
        });
        MaybeAsync::ready(res)
    }
}

impl ArchiveToc for UnityFsToc {
    fn tree(&self) -> &ArchiveTree {
        &self.tree
    }

    fn approx_bytes(&self) -> usize {
        self.tree.approx_bytes()
            + self.blocks.len() * std::mem::size_of::<BlockSpan>()
            + self.entries.len() * 64
    }

    fn open_entry(
        self: Arc<Self>,
        entry: &ArchiveEntryMeta,
        archive_plan: BlobPlan,
        archive_size: u64,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<BlobPlan>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let Some(rec) = self.entries.get(entry.entry_id) else {
            return MaybeAsync::ready(Err(VfsError::not_found("UnityFS entry missing")));
        };
        if rec.size == 0 {
            return MaybeAsync::ready(Ok(BlobPlan::from_memory(Bytes::new())));
        }

        if let Some((first_blk, last_blk)) = find_block_range(&self.blocks, rec.offset, rec.size) {
            let span = &self.blocks[first_blk..=last_blk];

            // Fast Path A: Uncompressed & unencrypted -> zero-copy subrange!
            if span
                .iter()
                .all(|b| b.compression == BlockCompression::None && !b.encrypted)
            {
                let first = span[0];
                let skip = rec.offset - first.uncompressed_offset;
                let phys_start = self
                    .data_offset
                    .saturating_add(first.stored_offset)
                    .saturating_add(skip);
                let contiguous = span.windows(2).all(|p| {
                    p[0].stored_offset + p[0].compressed_size as u64 == p[1].stored_offset
                });
                if contiguous && phys_start.saturating_add(rec.size) <= archive_size {
                    return MaybeAsync::ready(
                        archive_plan.subrange(LogicalRange::exact(phys_start, rec.size)),
                    );
                }
            }

            // Fast Path B: Unencrypted None / LZ4 / LZ4HC -> O(log B) block-indexed random access!
            if span.iter().all(|b| {
                !b.encrypted
                    && matches!(
                        b.compression,
                        BlockCompression::None | BlockCompression::Lz4
                    )
            }) {
                let reader = Arc::new(UnityFsBlockReader {
                    archive_plan,
                    data_offset: self.data_offset,
                    blocks: Arc::clone(&self.blocks),
                    entry_offset: rec.offset,
                    entry_size: rec.size,
                    hot_block: Mutex::new(None),
                });
                return MaybeAsync::ready(Ok(BlobPlan::from_reader(
                    reader,
                    LogicalRange::exact(0, rec.size),
                )));
            }
        }

        // Path C: LZMA or UnityCN-encrypted blocks -> cached full-entry decode.
        let cache_key = DecodedEntryKey {
            fingerprint: self.fingerprint,
            entry_index: entry.entry_id,
        };
        if let Some(cached) = self.decode_pool.get(cache_key) {
            return MaybeAsync::ready(Ok(BlobPlan::from_memory(cached)));
        }
        if rec.size > self.memory_limit_bytes {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::OutOfSpace,
                format!(
                    "UnityFS entry '{}' ({} B) exceeds decode memory_limit ({} B)",
                    rec.raw_path, rec.size, self.memory_limit_bytes
                ),
            )));
        }

        let raw_path = rec.raw_path.clone();
        let entry_offset = rec.offset;
        let entry_size = rec.size;
        let data_offset = self.data_offset;
        let blocks = Arc::clone(&self.blocks);
        let unitycn_key = self.unitycn_key;
        let decode_pool = Arc::clone(&self.decode_pool);
        let memory_limit_bytes = self.memory_limit_bytes;
        let ctx_c = ctx.clone();

        MaybeAsync::pending(async move {
            let bytes = blocking::unblock(move || -> VfsResult<Bytes> {
                ctx_c.cancel.check()?;
                if let Some(key) = unitycn_key {
                    let mut reader = open_rabex_encrypted(
                        || BlobPlanReadSeek::new(archive_plan.clone(), ctx_c.clone(), archive_size),
                        key,
                    )
                    .map_err(classify_rabex_err)?;
                    let mut file_ref = reader
                        .seek_file(&raw_path)
                        .ok_or_else(|| VfsError::not_found(format!("UnityFS entry '{raw_path}'")))?
                        .map_err(classify_rabex_err)?;
                    let data = file_ref.read().map_err(classify_rabex_err)?;
                    return Ok(Bytes::copy_from_slice(data));
                }

                // Unencrypted LZMA (works identically for v6 and v7/v8; solid bundles may have a
                // single LZMA block bounded by `memory_limit_bytes`).
                let Some((first_blk, last_blk)) = find_block_range(&blocks, entry_offset, entry_size)
                else {
                    return Err(VfsError::corrupt_archive(
                        "UnityFS LZMA entry range falls outside storage blocks",
                    ));
                };
                let max_blk = memory_limit_bytes.min(usize::MAX as u64) as usize;
                let mut out = Vec::with_capacity(entry_size as usize);
                for blk_idx in first_blk..=last_blk {
                    ctx_c.cancel.check()?;
                    let blk = blocks[blk_idx];
                    if blk.compressed_size as usize > max_blk
                        || blk.uncompressed_size as usize > max_blk
                    {
                        return Err(VfsError::new(
                            VfsErrorKind::OutOfSpace,
                            format!(
                                "UnityFS LZMA block ({} -> {} B) exceeds decode memory_limit ({max_blk} B)",
                                blk.compressed_size, blk.uncompressed_size
                            ),
                        ));
                    }
                    let phys_off = data_offset.saturating_add(blk.stored_offset);
                    let comp = read_exact_from_plan(
                        &archive_plan,
                        &ctx_c,
                        phys_off,
                        blk.compressed_size as usize,
                        "UnityFS block",
                    )?;
                    let dec = decompress_raw_block(
                        blk.compression,
                        &comp,
                        blk.uncompressed_size as usize,
                        max_blk,
                    )?;
                    let cur_stream = entry_offset + out.len() as u64;
                    let in_blk = (cur_stream - blk.uncompressed_offset) as usize;
                    let take = dec
                        .len()
                        .saturating_sub(in_blk)
                        .min(entry_size as usize - out.len());
                    out.extend_from_slice(&dec[in_blk..in_blk + take]);
                    if out.len() >= entry_size as usize {
                        break;
                    }
                }
                Ok(Bytes::from(out))
            })
            .await?;
            decode_pool.insert(cache_key, bytes.clone());
            Ok(BlobPlan::from_memory(bytes))
        })
    }
}

impl ArchiveFormat for UnityFsFormat {
    fn id(&self) -> &str {
        "unityfs"
    }

    fn display_name(&self) -> &str {
        "Unity AssetBundle (UnityFS)"
    }

    fn default_enabled(&self) -> bool {
        false
    }

    fn default_suffixes(&self) -> Vec<String> {
        vec![
            ".unity3d".to_string(),
            ".bundle".to_string(),
            ".ab".to_string(),
            ".assetbundle".to_string(),
        ]
    }

    fn matches_magic(&self, header: &[u8]) -> bool {
        header.starts_with(b"UnityFS\0")
    }

    fn options_tag(&self, opts: &ArchiveParseOpts) -> u64 {
        NodeKey::ROOT_SEED
            .derive(DOMAIN_UNITYFS_FORMAT)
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
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let opts_c = opts.clone();
        let ctx_c = ctx.clone();

        MaybeAsync::pending(async move {
            blocking::unblock(move || -> VfsResult<Arc<dyn ArchiveToc>> {
                let (parsed, matched_pw) = probe_password_pool(
                    input.fingerprint,
                    &opts_c.passwords,
                    &opts_c.password_cache,
                    &ctx_c,
                    true,
                    |pw_opt| {
                        if pw_opt.is_none() {
                            let mut src = BlobPlanReadSeek::new(
                                input.plan.clone(),
                                ctx_c.clone(),
                                input.size,
                            );
                            return parse_standard_unityfs(&mut src);
                        }
                        let pw = pw_opt.unwrap();
                        let Some(key) = parse_unitycn_key(pw) else {
                            return Err(VfsError::new(
                                VfsErrorKind::PermissionDenied,
                                "password candidate is not a 16-byte / 32-hex UnityCN key",
                            ));
                        };
                        let mut reader = open_rabex_encrypted(
                            || BlobPlanReadSeek::new(input.plan.clone(), ctx_c.clone(), input.size),
                            key,
                        )
                        .map_err(classify_rabex_err)?;
                        let data_offset = reader
                            .reader
                            .stream_position()
                            .map_err(classify_rabex_err)?;
                        let mut stored_off = 0u64;
                        let mut uncomp_off = 0u64;
                        let mut blocks = Vec::with_capacity(reader.blocks().len());
                        for b in reader.blocks() {
                            blocks.push(BlockSpan {
                                stored_offset: stored_off,
                                compressed_size: b.compressed_size,
                                uncompressed_offset: uncomp_off,
                                uncompressed_size: b.uncompressed_size,
                                compression: BlockCompression::from_flags(b.flags),
                                encrypted: (b.flags & BLOCK_ENCRYPTED_FLAG) != 0,
                            });
                            stored_off = stored_off.saturating_add(b.compressed_size as u64);
                            uncomp_off = uncomp_off.saturating_add(b.uncompressed_size as u64);
                        }
                        let files: Vec<(String, u64, u64, u32)> = reader
                            .files()
                            .iter()
                            .map(|f| (f.path.clone(), f.offset as u64, f.size as u64, f.flags))
                            .collect();
                        Ok((data_offset, blocks, files))
                    },
                )?;

                let (data_offset, blocks, files) = parsed;
                let unitycn_key = matched_pw.as_deref().and_then(parse_unitycn_key);

                let mut builder = ArchiveTreeBuilder::with_capacity(opts_c.duplicate_policy, files.len());
                let mut entries = Vec::with_capacity(files.len());
                for (raw_path, offset, size, nflags) in files {
                    ctx_c.cancel.check()?;
                    let entry_id = entries.len();
                    let normalized = raw_path.trim_start_matches(['/', '\\']);
                    let display_path = if normalized.is_empty() {
                        format!("entry_{entry_id}")
                    } else {
                        normalized.to_string()
                    };
                    let format_hint =
                        is_serialized_file_node(&display_path, nflags).then_some("unity_assets");
                    if builder.insert_file_with_format_hint(
                        &display_path,
                        entry_id,
                        size,
                        input.timestamps,
                        format_hint,
                    )? {
                        entries.push(UnityFsEntry {
                            raw_path,
                            offset,
                            size,
                        });
                    }
                }

                Ok(Arc::new(UnityFsToc {
                    tree: builder.finish(),
                    data_offset,
                    blocks: Arc::from(blocks),
                    entries,
                    unitycn_key,
                    fingerprint: input.fingerprint,
                    memory_limit_bytes: opts_c.memory_limit_bytes,
                    decode_pool: Arc::clone(&opts_c.decode_pool),
                }) as Arc<dyn ArchiveToc>)
            })
            .await
        })
    }
}
