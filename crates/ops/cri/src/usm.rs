//! CRIWARE Sofdec2 `.usm` (`CRID`) zero-copy multi-extent demuxer (`ArchiveFormat`).
//!
//! Demuxes interleaved `@SFV` (video: VP9 IVF / H.264 / MPEG-2), `@SFA` (audio: ADX / HCA),
//! and `@ALP` (alpha video) streams into virtual files backed by O(log N) extent tables without
//! buffering stream payloads in memory. Propagates video metadata (`video.width`, `video.height`,
//! `video.fps`, `video.codec`) in [`NodeMeta::attrs`] for downstream zero-copy `mux_mkv` remuxing.

use std::collections::BTreeMap;
use std::sync::Arc;

use anymount_archive::{
    ArchiveEntryMeta, ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveToc, ArchiveTree,
    ArchiveTreeBuilder, FormatOptionChoice, FormatOptionSpec, read_plan_blocking,
};
use anymount_core::{
    BlobExecutor, BlobPlan, BlobReader, IoCtx, LogicalRange, MaybeAsync, NodeAttrs, NodeKey,
    VfsError, VfsResult, node_attrs_from_pairs,
};
use bytes::{Bytes, BytesMut};

use crate::utf_table::parse_utf_table;

const DOMAIN_CRI_USM_OPTS: u64 = 0x4352_4955_534D_3031; // "CRIUSM01"
const USM_HEADER_LEN: usize = 32;
const SCAN_WINDOW_BYTES: usize = 64 * 1024;
const MAX_CHUNKS: usize = 2_000_000;
const MAX_UTF_HEADER_BYTES: usize = 256 * 1024;

/// CRIWARE Sofdec2 `.usm` container format driver (`id = "cri_usm"`, opt-in).
#[derive(Debug, Clone, Copy, Default)]
pub struct CriUsmFormat;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioDecryptMode {
    Auto,
    ForceOn,
    ForceOff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UsmMasks {
    video_mask1: [u8; 0x20],
    video_mask2: [u8; 0x20],
    audio_mask: [u8; 0x20],
}

impl UsmMasks {
    fn from_key(key: u64) -> Self {
        let k = key.to_le_bytes();
        let mut t = [0u8; 0x20];
        t[0x00] = k[0];
        t[0x01] = k[1];
        t[0x02] = k[2];
        t[0x03] = k[3].wrapping_sub(0x34);
        t[0x04] = k[4].wrapping_add(0xF9);
        t[0x05] = k[5] ^ 0x13;
        t[0x06] = k[6].wrapping_add(0x61);
        t[0x07] = t[0x00] ^ 0xFF;
        t[0x08] = t[0x02].wrapping_add(t[0x01]);
        t[0x09] = t[0x01].wrapping_sub(t[0x07]);
        t[0x0A] = t[0x02] ^ 0xFF;
        t[0x0B] = t[0x01] ^ 0xFF;
        t[0x0C] = t[0x0B].wrapping_add(t[0x09]);
        t[0x0D] = t[0x08].wrapping_sub(t[0x03]);
        t[0x0E] = t[0x0D] ^ 0xFF;
        t[0x0F] = t[0x0A].wrapping_sub(t[0x0B]);
        t[0x10] = t[0x08].wrapping_sub(t[0x0F]);
        t[0x11] = t[0x10] ^ t[0x07];
        t[0x12] = t[0x0F] ^ 0xFF;
        t[0x13] = t[0x03] ^ 0x10;
        t[0x14] = t[0x04].wrapping_sub(0x32);
        t[0x15] = t[0x05].wrapping_add(0xED);
        t[0x16] = t[0x06] ^ 0xF3;
        t[0x17] = t[0x13].wrapping_sub(t[0x0F]);
        t[0x18] = t[0x15].wrapping_add(t[0x07]);
        t[0x19] = 0x21u8.wrapping_sub(t[0x13]);
        t[0x1A] = t[0x14] ^ t[0x17];
        t[0x1B] = t[0x16].wrapping_add(t[0x16]);
        t[0x1C] = t[0x17].wrapping_add(0x44);
        t[0x1D] = t[0x03].wrapping_add(t[0x04]);
        t[0x1E] = t[0x05].wrapping_sub(t[0x16]);
        t[0x1F] = t[0x1D] ^ t[0x13];

        let video_mask1 = t;
        let mut video_mask2 = [0u8; 0x20];
        let mut audio_mask = [0u8; 0x20];
        const AUDIO_TAG: [u8; 4] = *b"URUC";
        for i in 0..0x20 {
            video_mask2[i] = t[i] ^ 0xFF;
            audio_mask[i] = if (i & 1) != 0 {
                AUDIO_TAG[(i >> 1) & 3]
            } else {
                t[i] ^ 0xFF
            };
        }
        Self {
            video_mask1,
            video_mask2,
            audio_mask,
        }
    }

    fn decrypt_video_chunk(&self, payload: &mut [u8]) {
        if payload.len() < 0x240 {
            return;
        }
        let body = &mut payload[0x40..];
        let mut m1 = self.video_mask1;
        let mut m2 = self.video_mask2;
        for (idx, b) in body[0x100..].iter_mut().enumerate() {
            let slot = idx & 0x1F;
            *b ^= m2[slot];
            m2[slot] = *b ^ self.video_mask2[slot];
        }
        for idx in 0..0x100 {
            let slot = idx & 0x1F;
            m1[slot] ^= body[0x100 + idx];
            body[idx] ^= m1[slot];
        }
    }

    fn decrypt_audio_chunk(&self, payload: &mut [u8]) {
        if payload.len() <= 0x140 {
            return;
        }
        for (idx, b) in payload[0x140..].iter_mut().enumerate() {
            *b ^= self.audio_mask[idx & 0x1F];
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkDecrypt {
    None,
    Video(UsmMasks),
    Audio(UsmMasks),
}

#[derive(Debug, Clone, Copy)]
struct UsmExtent {
    /// Exclusive end byte offset in the virtual demuxed track (`virt_end - len == virt_start`).
    virt_end: u64,
    /// Byte offset inside the source `.usm` archive.
    src_offset: u64,
    /// Payload length in bytes.
    len: u32,
}

#[derive(Debug)]
struct UsmTrackRecord {
    extents: Arc<[UsmExtent]>,
    total_size: u64,
    decrypt: ChunkDecrypt,
}

#[derive(Debug)]
struct CriUsmToc {
    tree: ArchiveTree,
    tracks: Vec<UsmTrackRecord>,
}

impl ArchiveToc for CriUsmToc {
    fn tree(&self) -> &ArchiveTree {
        &self.tree
    }

    fn approx_bytes(&self) -> usize {
        let ext_bytes: usize = self
            .tracks
            .iter()
            .map(|t| t.extents.len() * std::mem::size_of::<UsmExtent>() + 64)
            .sum();
        self.tree.approx_bytes() + ext_bytes + 128
    }

    fn open_entry(
        self: Arc<Self>,
        entry: &ArchiveEntryMeta,
        archive_plan: BlobPlan,
        _archive_size: u64,
        _ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<BlobPlan>> {
        let Some(rec) = self.tracks.get(entry.entry_id) else {
            return MaybeAsync::ready(Err(VfsError::not_found("USM track entry not found")));
        };
        if rec.total_size == 0 || rec.extents.is_empty() {
            return MaybeAsync::ready(Ok(BlobPlan::from_memory(Bytes::new())));
        }
        // Fast path: unencrypted single-extent track -> pure zero-copy subrange!
        if rec.decrypt == ChunkDecrypt::None && rec.extents.len() == 1 {
            let e = rec.extents[0];
            return MaybeAsync::ready(archive_plan.subrange(LogicalRange::exact(
                e.src_offset,
                u64::from(e.len),
            )));
        }
        let reader = Arc::new(UsmExtentReader {
            archive_plan,
            extents: Arc::clone(&rec.extents),
            total_size: rec.total_size,
            decrypt: rec.decrypt,
        });
        MaybeAsync::ready(Ok(BlobPlan::from_reader(
            reader,
            LogicalRange::exact(0, rec.total_size),
        )))
    }
}

#[derive(Debug)]
struct UsmExtentReader {
    archive_plan: BlobPlan,
    extents: Arc<[UsmExtent]>,
    total_size: u64,
    decrypt: ChunkDecrypt,
}

impl BlobReader for UsmExtentReader {
    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
        if offset >= self.total_size || len == 0 {
            return MaybeAsync::ready(Ok(Bytes::new()));
        }
        let max_len = (self.total_size - offset).min(len as u64) as usize;
        let first_idx = self.extents.partition_point(|e| e.virt_end <= offset);
        if first_idx >= self.extents.len() {
            return MaybeAsync::ready(Ok(Bytes::new()));
        }

        // Fast zero-copy path when unencrypted read falls cleanly inside a single extent
        let first = self.extents[first_idx];
        let first_start = first.virt_end - u64::from(first.len);
        let in_first = (offset - first_start) as usize;
        let avail_first = (first.len as usize).saturating_sub(in_first);
        if self.decrypt == ChunkDecrypt::None && max_len <= avail_first {
            return BlobExecutor::read_owned(
                &self.archive_plan,
                ctx,
                first.src_offset + in_first as u64,
                max_len,
            );
        }

        let plan = self.archive_plan.clone();
        let extents = Arc::clone(&self.extents);
        let decrypt = self.decrypt;
        let ctx = ctx.clone();

        MaybeAsync::pending(async move {
            let mut out = BytesMut::with_capacity(max_len);
            let mut cur_off = offset;
            let mut rem = max_len;
            let mut idx = first_idx;

            while rem > 0 && idx < extents.len() {
                ctx.cancel.check()?;
                let ext = extents[idx];
                let ext_start = ext.virt_end - u64::from(ext.len);
                let skip = cur_off.saturating_sub(ext_start) as usize;
                let take = ((ext.len as usize).saturating_sub(skip)).min(rem);
                if take == 0 {
                    idx += 1;
                    continue;
                }

                match decrypt {
                    ChunkDecrypt::None => {
                        let chunk = BlobExecutor::read_owned(
                            &plan,
                            &ctx,
                            ext.src_offset + skip as u64,
                            take,
                        )
                        .await?;
                        out.extend_from_slice(&chunk);
                        let got = chunk.len();
                        cur_off += got as u64;
                        rem = rem.saturating_sub(got);
                        if got < take {
                            break;
                        }
                    }
                    ChunkDecrypt::Video(masks) => {
                        let raw =
                            BlobExecutor::read_owned(&plan, &ctx, ext.src_offset, ext.len as usize)
                                .await?;
                        let mut buf = raw.to_vec();
                        masks.decrypt_video_chunk(&mut buf);
                        let end = (skip + take).min(buf.len());
                        if skip < end {
                            out.extend_from_slice(&buf[skip..end]);
                            let got = end - skip;
                            cur_off += got as u64;
                            rem = rem.saturating_sub(got);
                        } else {
                            break;
                        }
                    }
                    ChunkDecrypt::Audio(masks) => {
                        // Audio mask only touches bytes [0x140..] independently per byte!
                        let chunk = BlobExecutor::read_owned(
                            &plan,
                            &ctx,
                            ext.src_offset + skip as u64,
                            take,
                        )
                        .await?;
                        let mut buf = chunk.to_vec();
                        for (i, b) in buf.iter_mut().enumerate() {
                            let pos_in_chunk = skip + i;
                            if pos_in_chunk >= 0x140 {
                                *b ^= masks.audio_mask[(pos_in_chunk - 0x140) & 0x1F];
                            }
                        }
                        out.extend_from_slice(&buf);
                        let got = buf.len();
                        cur_off += got as u64;
                        rem = rem.saturating_sub(got);
                        if got < take {
                            break;
                        }
                    }
                }
                idx += 1;
            }
            Ok(out.freeze())
        })
    }
}

/// Buffered forward reader over a [`BlobPlan`] minimizing small 32-byte chunk header syscalls.
struct ScanReader<'a> {
    plan: &'a BlobPlan,
    ctx: &'a IoCtx,
    size: u64,
    buf: Vec<u8>,
    buf_start: u64,
    buf_len: usize,
}

impl<'a> ScanReader<'a> {
    fn new(plan: &'a BlobPlan, ctx: &'a IoCtx, size: u64) -> Self {
        Self {
            plan,
            ctx,
            size,
            buf: vec![0u8; SCAN_WINDOW_BYTES],
            buf_start: 0,
            buf_len: 0,
        }
    }

    fn read_exact_at(&mut self, offset: u64, dst: &mut [u8]) -> VfsResult<bool> {
        let Some(end) = offset.checked_add(dst.len() as u64) else {
            return Ok(false);
        };
        if end > self.size {
            return Ok(false);
        }
        // Serve directly from cached window when possible
        let buf_end = self.buf_start + self.buf_len as u64;
        if offset >= self.buf_start && end <= buf_end {
            let rel = (offset - self.buf_start) as usize;
            dst.copy_from_slice(&self.buf[rel..rel + dst.len()]);
            return Ok(true);
        }
        // Small reads refill the sliding window
        if dst.len() <= self.buf.len() / 2 {
            let want = (self.size - offset).min(self.buf.len() as u64) as usize;
            let got = read_full_blocking(self.plan, self.ctx, offset, &mut self.buf[..want])?;
            self.buf_start = offset;
            self.buf_len = got;
            if got < dst.len() {
                return Ok(false);
            }
            dst.copy_from_slice(&self.buf[..dst.len()]);
            return Ok(true);
        }
        let got = read_full_blocking(self.plan, self.ctx, offset, dst)?;
        Ok(got == dst.len())
    }
}

fn read_full_blocking(
    plan: &BlobPlan,
    ctx: &IoCtx,
    offset: u64,
    dst: &mut [u8],
) -> VfsResult<usize> {
    let mut filled = 0usize;
    while filled < dst.len() {
        ctx.cancel.check()?;
        let n = read_plan_blocking(plan, ctx, offset + filled as u64, &mut dst[filled..]).map_err(
            |e| {
                if ctx.cancel.is_cancelled() {
                    VfsError::cancelled()
                } else {
                    VfsError::new(anymount_core::VfsErrorKind::Io, format!("USM read failed: {e}"))
                }
            },
        )?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum StreamKind {
    Video,
    Audio,
    Alpha,
}

#[derive(Default)]
struct TrackAccum {
    extents: Vec<UsmExtent>,
    total_size: u64,
    width: Option<u32>,
    height: Option<u32>,
    fps_num: Option<u32>,
    fps_den: Option<u32>,
    header_frame_rate: Option<u32>,
    mpeg_codec: Option<u32>,
    first_chunk_sample: Option<Vec<u8>>,
    /// Sampled first 0x200 bytes of up to 64 VP9 keyframes (`plen >= 0x400`, skipping chunk 0)
    /// for 50-sigma encrypted-vs-plain detection and pure-analytical 56-bit USM key recovery.
    vp9_kf_samples: Vec<[u8; 0x200]>,
    /// Sampled `(stream_offset, first_1536_bytes)` of up to 8 `@SFA` chunks with `plen > 0x140`
    /// so `AudioDecryptMode::Auto` inspects actual `[0x140..]` payload bytes (not plaintext chunk 0).
    sfa_probe_chunks: Vec<(u64, Vec<u8>)>,
}

const MAX_USM_KF_SAMPLES: usize = 64;
const MAX_SFA_PROBE_CHUNKS: usize = 8;
const SFA_PROBE_BYTES: usize = 0x600;

/// Determines whether `@SFA` payload bytes `[0x140..]` are XOR-encrypted with `masks.audio_mask`.
fn detect_audio_encrypted(
    sample_raw: &[u8],
    sfa_chunks: &[(u64, Vec<u8>)],
    masks: &UsmMasks,
) -> bool {
    if sfa_chunks.is_empty() {
        return false;
    }

    // 1. ADX: check top 3 bits of every 18-byte block scale in `[0x140..]` (must be 0 for valid ADX)
    let is_adx = looks_like_adx(sample_raw);
    if is_adx {
        let data_off = u64::from(u16::from_be_bytes([sample_raw[2], sample_raw[3]])) + 4;
        let bsz = usize::from(sample_raw[5]);
        if (3..=64).contains(&bsz) {
            let mut raw_ok = 0usize;
            let mut dec_ok = 0usize;
            let mut total = 0usize;
            for (stream_off, chunk) in sfa_chunks {
                if chunk.len() <= 0x140 + bsz || *stream_off + 0x140 < data_off {
                    continue;
                }
                let rem = ((*stream_off + 0x140 - data_off) % bsz as u64) as usize;
                let start = 0x140 + ((bsz - rem) % bsz);
                let mut off = start;
                while off + 2 <= chunk.len() {
                    let r_sc = u16::from_be_bytes([chunk[off], chunk[off + 1]]);
                    let d0 = chunk[off] ^ masks.audio_mask[(off - 0x140) & 0x1F];
                    let d1 = chunk[off + 1] ^ masks.audio_mask[(off + 1 - 0x140) & 0x1F];
                    let d_sc = u16::from_be_bytes([d0, d1]);
                    total += 1;
                    if (r_sc & 0xE000) == 0 {
                        raw_ok += 1;
                    }
                    if (d_sc & 0xE000) == 0 {
                        dec_ok += 1;
                    }
                    off += bsz;
                }
            }
            if total > 0 {
                return dec_ok > raw_ok && dec_ok * 4 >= total * 3;
            }
        }
    }

    // 2. HCA: check `0xFFFF` frame sync words inside `[0x140..]` (preserved by HCA cipher, scrambled by USM mask)
    let is_hca = looks_like_hca(sample_raw);
    if is_hca && sample_raw.len() >= 24 {
        let hdr_size = u64::from(u16::from_be_bytes([sample_raw[6], sample_raw[7]]));
        let mut frame_size = 0usize;
        let mut pos = 8usize;
        while pos + 8 <= sample_raw.len() {
            let tag = [
                sample_raw[pos] & 0x7F,
                sample_raw[pos + 1] & 0x7F,
                sample_raw[pos + 2] & 0x7F,
                sample_raw[pos + 3] & 0x7F,
            ];
            if (&tag == b"comp" || &tag == b"dec\0") && pos + 6 <= sample_raw.len() {
                frame_size = u16::from_be_bytes([sample_raw[pos + 4], sample_raw[pos + 5]]) as usize;
                break;
            }
            pos += match &tag {
                b"fmt\0" => 16,
                b"vbr\0" => 8,
                b"ath\0" | b"ciph" => 6,
                b"loop" => 16,
                b"rva\0" => 8,
                _ => 4,
            };
        }
        if frame_size >= 8 {
            let mut raw_sync = 0usize;
            let mut dec_sync = 0usize;
            for (stream_off, chunk) in sfa_chunks {
                if chunk.len() <= 0x140 + 2 || *stream_off + 0x140 < hdr_size {
                    continue;
                }
                let rem = ((*stream_off + 0x140 - hdr_size) % frame_size as u64) as usize;
                let start = 0x140 + ((frame_size - rem) % frame_size);
                let mut off = start;
                while off + 2 <= chunk.len() {
                    if chunk[off] == 0xFF && chunk[off + 1] == 0xFF {
                        raw_sync += 1;
                    }
                    let d0 = chunk[off] ^ masks.audio_mask[(off - 0x140) & 0x1F];
                    let d1 = chunk[off + 1] ^ masks.audio_mask[(off + 1 - 0x140) & 0x1F];
                    if d0 == 0xFF && d1 == 0xFF {
                        dec_sync += 1;
                    }
                    off += frame_size;
                }
            }
            if raw_sync != dec_sync {
                return dec_sync > raw_sync;
            }
        }
    }

    // Fallback when `[0x140..]` cannot be probed conclusively: avoid mangling recognized ADX/HCA
    !is_adx && !is_hca
}

/// Detects whether sampled VP9 keyframes are CRI Sofdec2 USM-encrypted by comparing 1-bit excess
/// in the VP9 probability header `[0x40..0x80]` (raw vs key-independent Sofdec2 pre-decrypt).
fn is_vp9_usm_encrypted(kfs: &[[u8; 0x200]]) -> bool {
    if kfs.len() < 4 {
        return false;
    }
    let n_bits = (kfs.len() * 64 * 8) as f64;
    let mut raw_ones = 0usize;
    let mut dec_ones = 0usize;
    for kf in kfs {
        for j in 0..64 {
            raw_ones += kf[0x40 + j].count_ones() as usize;
            dec_ones += (kf[0x40 + j] ^ kf[0x140 + j] ^ 0xFF).count_ones() as usize;
        }
    }
    let denom = n_bits.sqrt();
    let z_raw = (2.0 * raw_ones as f64 - n_bits) / denom;
    let z_dec = (2.0 * dec_ones as f64 - n_bits) / denom;
    z_dec > 5.0 && z_dec > z_raw + 3.0
}

/// 0-KB pure-analytical 56-bit CRI Sofdec2 USM key recovery from VP9 keyframes.
///
/// Exploits the 1-bit bias of VP9's boolean probability header in blocks `b=2` (`0x80..0xA0`)
/// and `b=3` (`0xA0..0xC0`), where Sofdec2 decryption simplifies linearly to `obs ^ video_mask1[j]`,
/// then solves the 32-byte `video_mask1` schedule via a 7-stage coupled byte DAG (~1 ms).
fn recover_vp9_usm_key(kfs: &[[u8; 0x200]]) -> Option<u64> {
    if !is_vp9_usm_encrypted(kfs) {
        return None;
    }
    let mut w = [[0i32; 8]; 32];
    for kf in kfs {
        for (j, wj) in w.iter_mut().enumerate() {
            let obs2 = kf[0x80 + j] ^ kf[0x180 + j] ^ kf[0x140 + j];
            let obs3 = kf[0xA0 + j] ^ kf[0x1A0 + j] ^ kf[0x160 + j];
            for (bit, slot) in wj.iter_mut().enumerate() {
                *slot += if ((obs2 >> bit) & 1) == 0 { 1 } else { -1 };
                *slot += if ((obs3 >> bit) & 1) == 0 { 1 } else { -1 };
            }
        }
    }
    let mut s = [[0i32; 256]; 32];
    for (sj, wj) in s.iter_mut().zip(w.iter()) {
        for (val, dst) in sj.iter_mut().enumerate() {
            let mut sc = 0i32;
            for (bit, &wb) in wj.iter().enumerate() {
                sc += if ((val >> bit) & 1) != 0 { wb } else { -wb };
            }
            *dst = sc;
        }
    }

    // Stage 1: k0 -> t0, t7
    let mut st1: Vec<(i32, u8)> = (0u8..=255)
        .map(|k0| (s[0][usize::from(k0)] + s[7][usize::from(k0 ^ 0xFF)], k0))
        .collect();
    st1.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
    st1.truncate(24);

    // Stage 2: (k0, k1) -> t1, t9, t11, t12
    let mut st2: Vec<(i32, u8, u8)> = Vec::with_capacity(24 * 256);
    for &(sc0, k0) in &st1 {
        let t7 = k0 ^ 0xFF;
        for k1 in 0u8..=255 {
            let t9 = k1.wrapping_sub(t7);
            let t11 = k1 ^ 0xFF;
            let t12 = t11.wrapping_add(t9);
            let sc = sc0
                + s[1][usize::from(k1)]
                + s[9][usize::from(t9)]
                + s[11][usize::from(t11)]
                + s[12][usize::from(t12)];
            st2.push((sc, k0, k1));
        }
    }
    st2.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
    st2.truncate(32);

    // Stage 3: (k0, k1, k2) -> t2, t8, t10, t15, t16, t17, t18
    let mut st3: Vec<(i32, u8, u8, u8, u8, u8)> = Vec::with_capacity(32 * 256);
    for &(sc1, k0, k1) in &st2 {
        let t7 = k0 ^ 0xFF;
        let t11 = k1 ^ 0xFF;
        for k2 in 0u8..=255 {
            let t8 = k2.wrapping_add(k1);
            let t10 = k2 ^ 0xFF;
            let t15 = t10.wrapping_sub(t11);
            let t16 = t8.wrapping_sub(t15);
            let t17 = t16 ^ t7;
            let t18 = t15 ^ 0xFF;
            let sc = sc1
                + s[2][usize::from(k2)]
                + s[8][usize::from(t8)]
                + s[10][usize::from(t10)]
                + s[15][usize::from(t15)]
                + s[16][usize::from(t16)]
                + s[17][usize::from(t17)]
                + s[18][usize::from(t18)];
            st3.push((sc, k0, k1, k2, t8, t15));
        }
    }
    st3.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
    st3.truncate(24);

    // Stage 4: add k3 -> t3, t13, t14, t19, t23, t25, t28
    struct Stage4 {
        sc: i32,
        k: [u8; 4],
        t3: u8,
        t19: u8,
        t23: u8,
    }
    let mut st4: Vec<Stage4> = Vec::with_capacity(24 * 256);
    for &(sc2, k0, k1, k2, t8, t15) in &st3 {
        for k3 in 0u8..=255 {
            let t3 = k3.wrapping_sub(0x34);
            let t13 = t8.wrapping_sub(t3);
            let t14 = t13 ^ 0xFF;
            let t19 = t3 ^ 0x10;
            let t23 = t19.wrapping_sub(t15);
            let t25 = 0x21u8.wrapping_sub(t19);
            let t28 = t23.wrapping_add(0x44);
            let sc = sc2
                + s[3][usize::from(t3)]
                + s[13][usize::from(t13)]
                + s[14][usize::from(t14)]
                + s[19][usize::from(t19)]
                + s[23][usize::from(t23)]
                + s[25][usize::from(t25)]
                + s[28][usize::from(t28)];
            st4.push(Stage4 {
                sc,
                k: [k0, k1, k2, k3],
                t3,
                t19,
                t23,
            });
        }
    }
    st4.sort_unstable_by_key(|a| std::cmp::Reverse(a.sc));
    st4.truncate(16);

    // Stage 5: add k4 -> t4, t20, t26, t29, t31
    let mut st5: Vec<(i32, [u8; 5])> = Vec::with_capacity(16 * 256);
    for item in &st4 {
        for k4 in 0u8..=255 {
            let t4 = k4.wrapping_add(0xF9);
            let t20 = t4.wrapping_sub(0x32);
            let t26 = t20 ^ item.t23;
            let t29 = item.t3.wrapping_add(t4);
            let t31 = t29 ^ item.t19;
            let sc = item.sc
                + s[4][usize::from(t4)]
                + s[20][usize::from(t20)]
                + s[26][usize::from(t26)]
                + s[29][usize::from(t29)]
                + s[31][usize::from(t31)];
            st5.push((sc, [item.k[0], item.k[1], item.k[2], item.k[3], k4]));
        }
    }
    st5.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
    st5.truncate(16);

    // Stage 6: add (k5, k6) -> t5, t21, t24, t6, t22, t27, t30 (depends only on k0, k5, k6)
    let mut k56_cache: BTreeMap<u8, (i32, u8, u8)> = BTreeMap::new();
    let mut best_score = i32::MIN;
    let mut best_key = 0u64;

    for &(sc4, [k0, k1, k2, k3, k4]) in &st5 {
        let (sc56, k5, k6) = *k56_cache.entry(k0).or_insert_with(|| {
            let t7 = k0 ^ 0xFF;
            let mut b5: Vec<(i32, u8, u8)> = (0u8..=255)
                .map(|k5| {
                    let t5 = k5 ^ 0x13;
                    let t21 = t5.wrapping_add(0xED);
                    let t24 = t21.wrapping_add(t7);
                    (
                        s[5][usize::from(t5)] + s[21][usize::from(t21)] + s[24][usize::from(t24)],
                        k5,
                        t5,
                    )
                })
                .collect();
            b5.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
            b5.truncate(24);

            let mut best = (i32::MIN, 0u8, 0u8);
            for &(sc5, k5, t5) in &b5 {
                for k6 in 0u8..=255 {
                    let t6 = k6.wrapping_add(0x61);
                    let t22 = t6 ^ 0xF3;
                    let t27 = t22.wrapping_add(t22);
                    let t30 = t5.wrapping_sub(t22);
                    let sc = sc5
                        + s[6][usize::from(t6)]
                        + s[22][usize::from(t22)]
                        + s[27][usize::from(t27)]
                        + s[30][usize::from(t30)];
                    if sc > best.0 {
                        best = (sc, k5, k6);
                    }
                }
            }
            best
        });
        let total = sc4 + sc56;
        if total > best_score {
            best_score = total;
            best_key = u64::from_le_bytes([k0, k1, k2, k3, k4, k5, k6, 0]);
        }
    }

    // Verify statistical significance (> 6 sigma above noise across all 2 * 32 * 8 bits/keyframe)
    let total_bits = (kfs.len() * 64 * 8) as f64;
    let z = best_score as f64 / total_bits.sqrt();
    if z > 6.0 && best_key != 0 {
        Some(best_key)
    } else {
        None
    }
}

fn parse_bool_opt(raw: Option<&str>, default: bool) -> Result<bool, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(default),
        Some("true" | "1" | "yes" | "on") => Ok(true),
        Some("false" | "0" | "no" | "off") => Ok(false),
        Some(other) => Err(format!(
            "invalid boolean option '{other}' (expected 'true' or 'false')"
        )),
    }
}

fn parse_usm_key(raw: &str) -> Result<Option<u64>, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let val = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
            .map_err(|_| format!("invalid hex cri_usm.key '{s}' (expected 64-bit integer)"))?
    } else if s.bytes().any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F')) {
        u64::from_str_radix(s, 16)
            .map_err(|_| format!("invalid hex cri_usm.key '{s}' (expected 64-bit integer)"))?
    } else {
        s.parse::<u64>()
            .map_err(|_| format!("invalid cri_usm.key '{s}' (expected 64-bit integer)"))?
    };
    Ok(if val == 0 { None } else { Some(val) })
}

fn parse_audio_decrypt_mode(raw: Option<&str>) -> Result<AudioDecryptMode, String> {
    match raw.map(str::trim).unwrap_or("auto") {
        "" | "auto" => Ok(AudioDecryptMode::Auto),
        "true" | "1" | "yes" | "on" => Ok(AudioDecryptMode::ForceOn),
        "false" | "0" | "no" | "off" => Ok(AudioDecryptMode::ForceOff),
        other => Err(format!(
            "invalid cri_usm.decrypt_audio '{other}' (expected 'auto', 'true', or 'false')"
        )),
    }
}

fn looks_like_adx(sample: &[u8]) -> bool {
    if sample.len() < 20 || sample[0] != 0x80 || sample[1] != 0x00 {
        return false;
    }
    let copyright_off = u16::from_be_bytes([sample[2], sample[3]]) as usize;
    if !(20..=4096).contains(&copyright_off) {
        return false;
    }
    if copyright_off + 4 <= sample.len() {
        &sample[copyright_off - 2..copyright_off + 4] == b"(c)CRI"
    } else {
        // Sample buffer shorter than copyright offset: check standard ADX header fields
        let enc = sample[4];
        let bsz = sample[5];
        let depth = sample[6];
        let ch = sample[7];
        matches!(enc, 2..=4) && bsz == 18 && depth == 4 && (1..=8).contains(&ch)
    }
}

fn looks_like_hca(sample: &[u8]) -> bool {
    if sample.len() < 8 {
        return false;
    }
    let tag = [
        sample[0] & 0x7F,
        sample[1] & 0x7F,
        sample[2] & 0x7F,
        sample[3] & 0x7F,
    ];
    &tag == b"HCA\0"
}

fn looks_like_ivf(sample: &[u8]) -> bool {
    sample.len() >= 12 && &sample[0..4] == b"DKIF"
}

fn looks_like_mpeg2(sample: &[u8]) -> bool {
    sample.len() >= 4 && &sample[0..4] == b"\x00\x00\x01\xB3"
}

fn looks_like_h264(sample: &[u8]) -> bool {
    (sample.len() >= 4 && &sample[0..4] == b"\x00\x00\x00\x01")
        || (sample.len() >= 3 && &sample[0..3] == b"\x00\x00\x01")
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

fn parse_usm_toc(input: ArchiveInput, opts: &ArchiveParseOpts, ctx: &IoCtx) -> VfsResult<CriUsmToc> {
    let key_str = opts.format_options.get("cri_usm", "key").unwrap_or("");
    let key = parse_usm_key(key_str).map_err(VfsError::corrupt_archive)?;
    let explicit_masks = key.map(UsmMasks::from_key);
    let auto_recover = parse_bool_opt(opts.format_options.get("cri_usm", "auto_recover"), true)
        .map_err(VfsError::corrupt_archive)?;
    let audio_mode = parse_audio_decrypt_mode(opts.format_options.get("cri_usm", "decrypt_audio"))
        .map_err(VfsError::corrupt_archive)?;

    let mut scanner = ScanReader::new(&input.plan, ctx, input.size);
    let mut hdr = [0u8; USM_HEADER_LEN];
    if !scanner.read_exact_at(0, &mut hdr)? || &hdr[0..4] != b"CRID" {
        return Err(VfsError::corrupt_archive("missing CRID magic in .usm file"));
    }

    let mut streams: BTreeMap<(StreamKind, u8), TrackAccum> = BTreeMap::new();
    let mut pos = 0u64;
    let mut chunk_count = 0usize;

    while pos + USM_HEADER_LEN as u64 <= input.size {
        ctx.cancel.check()?;
        if chunk_count >= MAX_CHUNKS {
            return Err(VfsError::corrupt_archive("USM chunk count exceeds safety limit"));
        }
        chunk_count += 1;
        if !scanner.read_exact_at(pos, &mut hdr)? {
            break;
        }
        let magic = &hdr[0..4];
        let chunk_size = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
        if chunk_size < 24 {
            break;
        }
        let Some(next_pos) = pos.checked_add(8).and_then(|v| v.checked_add(chunk_size)) else {
            break;
        };
        if next_pos > input.size {
            break;
        }

        let data_offset = u64::from(hdr[9]);
        let padding_size = u64::from(u16::from_be_bytes([hdr[10], hdr[11]]));
        let chno = hdr[12];
        let data_type = hdr[15];
        let frame_rate = u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);

        let payload_rel = data_offset;
        let payload_len = chunk_size
            .saturating_sub(payload_rel)
            .saturating_sub(padding_size);
        let payload_off = pos + 8 + payload_rel;

        let kind_opt = match magic {
            b"@SFV" => Some(StreamKind::Video),
            b"@SFA" => Some(StreamKind::Audio),
            b"@ALP" => Some(StreamKind::Alpha),
            _ => None,
        };

        if let Some(kind) = kind_opt {
            let acc = streams.entry((kind, chno)).or_default();
            if frame_rate > 0 && acc.header_frame_rate.is_none() {
                acc.header_frame_rate = Some(frame_rate);
            }
            if data_type == 1 && payload_len > 0 && payload_len <= MAX_UTF_HEADER_BYTES as u64 {
                let mut utf_buf = vec![0u8; payload_len as usize];
                if scanner.read_exact_at(payload_off, &mut utf_buf)?
                    && let Some(tbl) = parse_utf_table(&utf_buf)
                {
                    if let Some(w) = tbl.first_u32("width") {
                        acc.width = Some(w);
                    }
                    if let Some(h) = tbl.first_u32("height") {
                        acc.height = Some(h);
                    }
                    if let Some(n) = tbl.first_u32("framerate_n")
                        && n > 0
                    {
                        acc.fps_num = Some(n);
                    }
                    if let Some(d) = tbl.first_u32("framerate_d")
                        && d > 0
                    {
                        acc.fps_den = Some(d);
                    }
                    if let Some(c) = tbl.first_u32("mpeg_codec") {
                        acc.mpeg_codec = Some(c);
                    }
                }
            } else if data_type == 0 && payload_len > 0 {
                if acc.first_chunk_sample.is_none() {
                    let cap = if kind == StreamKind::Audio {
                        SFA_PROBE_BYTES
                    } else {
                        0x300
                    };
                    let want = payload_len.min(cap as u64) as usize;
                    let mut sample = vec![0u8; want];
                    if scanner.read_exact_at(payload_off, &mut sample)? {
                        if kind == StreamKind::Audio && sample.len() > 0x140 + 36 {
                            acc.sfa_probe_chunks.push((acc.total_size, sample.clone()));
                        }
                        acc.first_chunk_sample = Some(sample);
                    }
                } else if kind == StreamKind::Video
                    && explicit_masks.is_none()
                    && auto_recover
                    && payload_len >= 0x400
                    && acc.vp9_kf_samples.len() < MAX_USM_KF_SAMPLES
                {
                    let mut kf_buf = [0u8; 0x200];
                    if scanner.read_exact_at(payload_off, &mut kf_buf)?
                        && (kf_buf[12] & 0xC4) == 0x80
                    {
                        acc.vp9_kf_samples.push(kf_buf);
                    }
                } else if kind == StreamKind::Audio
                    && payload_len > 0x140 + 36
                    && acc.sfa_probe_chunks.len() < MAX_SFA_PROBE_CHUNKS
                {
                    let want = payload_len.min(SFA_PROBE_BYTES as u64) as usize;
                    let mut buf = vec![0u8; want];
                    if scanner.read_exact_at(payload_off, &mut buf)? {
                        acc.sfa_probe_chunks.push((acc.total_size, buf));
                    }
                }
                let Some(new_total) = acc.total_size.checked_add(payload_len) else {
                    return Err(VfsError::corrupt_archive("USM stream size overflow"));
                };
                acc.total_size = new_total;
                acc.extents.push(UsmExtent {
                    virt_end: new_total,
                    src_offset: payload_off,
                    len: payload_len as u32,
                });
            }
        }

        pos = next_pos;
    }

    let mut builder = ArchiveTreeBuilder::new(opts.duplicate_policy);
    let mut tracks = Vec::with_capacity(streams.len());
    let mut effective_masks = explicit_masks;

    for ((kind, chno), acc) in streams {
        if acc.total_size == 0 || acc.extents.is_empty() {
            continue;
        }
        let sample_raw = acc.first_chunk_sample.as_deref().unwrap_or(&[]);

        if kind == StreamKind::Video
            && effective_masks.is_none()
            && auto_recover
            && (looks_like_ivf(sample_raw) || acc.mpeg_codec == Some(9))
            && let Some(recovered_key) = recover_vp9_usm_key(&acc.vp9_kf_samples)
        {
            effective_masks = Some(UsmMasks::from_key(recovered_key));
        }

        let (decrypt, probed_sample): (ChunkDecrypt, Vec<u8>) = match (kind, effective_masks) {
            (StreamKind::Video | StreamKind::Alpha, Some(m)) => {
                // CRI Sofdec2 leaves bytes [0x00..0x40] (and chunks < 0x240) plaintext, so
                // `sample_raw` begins with `DKIF` even on encrypted USMs; always decrypt when
                // a key is explicitly configured or auto-recovered.
                let mut dec = sample_raw.to_vec();
                m.decrypt_video_chunk(&mut dec);
                (ChunkDecrypt::Video(m), dec)
            }
            (StreamKind::Audio, Some(m)) => match audio_mode {
                AudioDecryptMode::ForceOff => (ChunkDecrypt::None, sample_raw.to_vec()),
                AudioDecryptMode::ForceOn => {
                    let mut dec = sample_raw.to_vec();
                    m.decrypt_audio_chunk(&mut dec);
                    (ChunkDecrypt::Audio(m), dec)
                }
                AudioDecryptMode::Auto => {
                    if detect_audio_encrypted(sample_raw, &acc.sfa_probe_chunks, &m) {
                        let mut dec = sample_raw.to_vec();
                        m.decrypt_audio_chunk(&mut dec);
                        (ChunkDecrypt::Audio(m), dec)
                    } else {
                        (ChunkDecrypt::None, sample_raw.to_vec())
                    }
                }
            },
            _ => (ChunkDecrypt::None, sample_raw.to_vec()),
        };

        let (name, attrs): (String, Option<NodeAttrs>) = match kind {
            StreamKind::Video | StreamKind::Alpha => {
                let (ext, codec_name) = if looks_like_ivf(&probed_sample) || acc.mpeg_codec == Some(9)
                {
                    ("ivf", "vp9")
                } else if looks_like_mpeg2(&probed_sample) || acc.mpeg_codec == Some(1) {
                    ("m2v", "mpeg2")
                } else if looks_like_h264(&probed_sample) || acc.mpeg_codec == Some(5) {
                    ("h264", "h264")
                } else {
                    ("bin", "unknown")
                };
                let base = if kind == StreamKind::Alpha {
                    if chno == 0 {
                        format!("alpha.{ext}")
                    } else {
                        format!("alpha_{chno}.{ext}")
                    }
                } else if chno == 0 {
                    format!("video.{ext}")
                } else {
                    format!("video_{chno}.{ext}")
                };

                let mut kv: Vec<(String, String)> = Vec::new();
                kv.push(("cri.usm".to_string(), "1".to_string()));
                kv.push(("video.codec".to_string(), codec_name.to_string()));
                if let Some(w) = acc.width {
                    kv.push(("video.width".to_string(), w.to_string()));
                }
                if let Some(h) = acc.height {
                    kv.push(("video.height".to_string(), h.to_string()));
                }
                if let (Some(n), Some(d)) = (acc.fps_num, acc.fps_den) {
                    let g = gcd_u32(n, d);
                    kv.push(("video.fps".to_string(), format!("{}/{}", n / g, d / g)));
                } else if let Some(fr) = acc.header_frame_rate
                    && fr > 0
                {
                    let g = gcd_u32(fr, 100);
                    kv.push(("video.fps".to_string(), format!("{}/{}", fr / g, 100 / g)));
                }
                let borrowed: Vec<(&str, &str)> =
                    kv.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                (base, node_attrs_from_pairs(borrowed))
            }
            StreamKind::Audio => {
                let ext = if looks_like_adx(&probed_sample) {
                    "adx"
                } else if looks_like_hca(&probed_sample) {
                    "hca"
                } else {
                    "bin"
                };
                let fname = format!("audio_{chno}.{ext}");
                let attrs = node_attrs_from_pairs([("cri.usm", "1")]);
                (fname, attrs)
            }
        };

        let entry_id = tracks.len();
        tracks.push(UsmTrackRecord {
            extents: Arc::from(acc.extents),
            total_size: acc.total_size,
            decrypt,
        });
        builder.insert_file_with_attrs(&name, entry_id, acc.total_size, input.timestamps, attrs)?;
    }

    if tracks.is_empty() {
        return Err(VfsError::corrupt_archive(
            "USM container contained no video or audio tracks",
        ));
    }

    Ok(CriUsmToc {
        tree: builder.finish(),
        tracks,
    })
}

impl ArchiveFormat for CriUsmFormat {
    fn id(&self) -> &str {
        "cri_usm"
    }

    fn display_name(&self) -> &str {
        "CRI Sofdec2 USM"
    }

    fn default_enabled(&self) -> bool {
        false
    }

    fn default_suffixes(&self) -> Vec<String> {
        vec![".usm".to_string()]
    }

    fn matches_magic(&self, header: &[u8]) -> bool {
        header.len() >= 4 && &header[0..4] == b"CRID"
    }

    fn format_option_specs(&self) -> Vec<FormatOptionSpec> {
        vec![
            FormatOptionSpec {
                key: "auto_recover".to_string(),
                label: "Auto-recover VP9 USM key".to_string(),
                description: "Automatically detect and recover unknown 56-bit CRI Sofdec2 USM encryption keys on encrypted VP9 .usm streams when no explicit key is configured.".to_string(),
                default: "true".to_string(),
                choices: vec![
                    FormatOptionChoice::new("true", "Enabled (recommended)"),
                    FormatOptionChoice::new("false", "Disabled"),
                ],
            },
            FormatOptionSpec {
                key: "key".to_string(),
                label: "USM decryption key".to_string(),
                description: "Optional 64-bit CRI Sofdec2 USM decryption key (hex 0x... or decimal). Overrides auto-recovery when set.".to_string(),
                default: String::new(),
                choices: Vec::new(),
            },
            FormatOptionSpec {
                key: "decrypt_audio".to_string(),
                label: "Decrypt USM audio".to_string(),
                description: "Whether to apply USM audio XOR mask to @SFA chunks when a key is active (auto inspects @SFA payloads past 0x140 to distinguish encrypted vs plaintext ADX/HCA).".to_string(),
                default: "auto".to_string(),
                choices: vec![
                    FormatOptionChoice::new("auto", "Auto-detect (recommended)"),
                    FormatOptionChoice::new("true", "Always decrypt @SFA"),
                    FormatOptionChoice::new("false", "Never decrypt @SFA"),
                ],
            },
        ]
    }

    fn validate_format_options(&self, opts: &BTreeMap<String, String>) -> Result<(), String> {
        for (k, v) in opts {
            match k.as_str() {
                "auto_recover" => {
                    let _ = parse_bool_opt(Some(v.as_str()), true)?;
                }
                "key" => {
                    let _ = parse_usm_key(v)?;
                }
                "decrypt_audio" => {
                    let _ = parse_audio_decrypt_mode(Some(v.as_str()))?;
                }
                other => {
                    return Err(format!(
                        "format 'cri_usm' does not recognize format_options key '{other}' (expected 'auto_recover', 'key', or 'decrypt_audio')"
                    ));
                }
            }
        }
        Ok(())
    }

    fn options_tag(&self, opts: &ArchiveParseOpts) -> u64 {
        NodeKey::ROOT_SEED
            .derive(DOMAIN_CRI_USM_OPTS)
            .derive(opts.duplicate_policy.as_u64())
            .derive(opts.format_options.hash_for_format(self.id()))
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
            let toc = blocking::unblock(move || parse_usm_toc(input, &opts, &ctx)).await?;
            Ok(Arc::new(toc) as Arc<dyn ArchiveToc>)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anymount_archive::{ArchivePool, UnpackNode};
    use anymount_core::{FsNode, VfsPathRef};
    use anymount_source_memfs::MemFs;

    fn encrypt_video_chunk_for_test(masks: &UsmMasks, payload: &mut [u8]) {
        if payload.len() < 0x240 {
            return;
        }
        let body = &mut payload[0x40..];
        let mut m1 = masks.video_mask1;
        let mut m2 = masks.video_mask2;
        // Reverse of decrypt_video_chunk:
        // First pass encrypts body[0..0x100] using plaintext body[0x100..0x200]
        for idx in 0..0x100 {
            let slot = idx & 0x1F;
            m1[slot] ^= body[0x100 + idx];
            body[idx] ^= m1[slot];
        }
        // Second pass encrypts body[0x100..] using m2 rolling on plaintext ^ video_mask2
        for (idx, b) in body[0x100..].iter_mut().enumerate() {
            let slot = idx & 0x1F;
            let plain = *b;
            *b = plain ^ m2[slot];
            m2[slot] = plain ^ masks.video_mask2[slot];
        }
    }

    fn push_usm_chunk(
        out: &mut Vec<u8>,
        magic: &[u8; 4],
        chno: u8,
        data_type: u8,
        frame_rate: u32,
        payload: &[u8],
    ) {
        let pad = (4 - (payload.len() % 4)) % 4;
        let chunk_size = (24 + payload.len() + pad) as u32;
        out.extend_from_slice(magic);
        out.extend_from_slice(&chunk_size.to_be_bytes());
        out.push(0); // reserved
        out.push(0x18); // data_offset = 24
        out.extend_from_slice(&(pad as u16).to_be_bytes());
        out.push(chno);
        out.extend_from_slice(&[0, 0]);
        out.push(data_type);
        out.extend_from_slice(&0u32.to_be_bytes()); // frame_time
        out.extend_from_slice(&frame_rate.to_be_bytes());
        out.extend_from_slice(&[0u8; 8]);
        out.extend_from_slice(payload);
        out.resize(out.len() + pad, 0);
    }

    fn build_minimal_sfv_utf(width: u32, height: u32, fps_n: u32, fps_d: u32, codec: u32) -> Vec<u8> {
        // 5 per-row u32 columns: width, height, framerate_n, framerate_d, mpeg_codec
        let names = ["width", "height", "framerate_n", "framerate_d", "mpeg_codec"];
        let vals = [width, height, fps_n, fps_d, codec];
        let mut strings = vec![0u8]; // offset 0 = ""
        let mut name_offs = Vec::new();
        for n in names {
            name_offs.push(strings.len() as u32);
            strings.extend_from_slice(n.as_bytes());
            strings.push(0);
        }
        let col_schema_len = names.len() * 5; // 1B flags + 4B name_off
        let rows_off = (24 + col_schema_len) as u32;
        let row_stride = (names.len() * 4) as u16;
        let strings_off = rows_off + u32::from(row_stride);
        let data_off = strings_off + strings.len() as u32;

        let mut body = Vec::new();
        body.extend_from_slice(&rows_off.to_be_bytes());
        body.extend_from_slice(&strings_off.to_be_bytes());
        body.extend_from_slice(&data_off.to_be_bytes());
        body.extend_from_slice(&0u32.to_be_bytes()); // table name ""
        body.extend_from_slice(&(names.len() as u16).to_be_bytes());
        body.extend_from_slice(&row_stride.to_be_bytes());
        body.extend_from_slice(&1u32.to_be_bytes()); // 1 row
        for off in name_offs {
            body.push(0x50 | 0x04); // has_name | per_row | u32
            body.extend_from_slice(&off.to_be_bytes());
        }
        for v in vals {
            body.extend_from_slice(&v.to_be_bytes());
        }
        body.extend_from_slice(&strings);

        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(b"@UTF");
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn usm_video_mask_roundtrip_is_exact() {
        let masks = UsmMasks::from_key(0x0011_2233_4455_6677);
        let plain: Vec<u8> = (0..1024usize).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
        let mut buf = plain.clone();
        encrypt_video_chunk_for_test(&masks, &mut buf);
        assert_ne!(buf, plain);
        masks.decrypt_video_chunk(&mut buf);
        assert_eq!(buf, plain);
    }

    #[test]
    fn cri_usm_demuxes_interleaved_ivf_and_adx_with_attrs_and_random_seeks() {
        futures_lite::future::block_on(async {
            // Synthetic VP9 IVF header + 2 frame chunks
            let mut ivf_part1 = b"DKIF\x00\x00\x20\x00VP90".to_vec();
            ivf_part1.resize(64, 0xAA);
            let ivf_part2 = vec![0xBB; 128];
            let mut expected_ivf = ivf_part1.clone();
            expected_ivf.extend_from_slice(&ivf_part2);

            // Synthetic ADX header + payload split across 2 @SFA chunks
            let mut adx_part1 = vec![0u8; 40];
            adx_part1[0..2].copy_from_slice(&[0x80, 0x00]);
            adx_part1[2..4].copy_from_slice(&28u16.to_be_bytes()); // copyright_off = 28 -> data at 32
            adx_part1[4] = 3;
            adx_part1[5] = 18;
            adx_part1[6] = 4;
            adx_part1[7] = 2;
            adx_part1[26..32].copy_from_slice(b"(c)CRI");
            let adx_part2 = vec![0x55; 72];
            let mut expected_adx = adx_part1.clone();
            expected_adx.extend_from_slice(&adx_part2);

            let sfv_utf = build_minimal_sfv_utf(1920, 1080, 30000, 1001, 9);

            let mut usm = Vec::new();
            push_usm_chunk(&mut usm, b"CRID", 0, 1, 0, b"CRID_HDR");
            push_usm_chunk(&mut usm, b"@SFV", 0, 1, 2997, &sfv_utf);
            push_usm_chunk(&mut usm, b"@SFV", 0, 0, 2997, &ivf_part1);
            push_usm_chunk(&mut usm, b"@SFA", 0, 0, 0, &adx_part1);
            push_usm_chunk(&mut usm, b"@SFV", 0, 0, 2997, &ivf_part2);
            push_usm_chunk(&mut usm, b"@SFA", 0, 0, 0, &adx_part2);

            let mem = Arc::new(MemFs::new(0xC001));
            mem.state()
                .insert_file(VfsPathRef::from_canonical("Movie/ending.usm").unwrap(), usm)
                .unwrap();

            let unpack = UnpackNode::new(
                mem,
                vec![Arc::new(CriUsmFormat) as Arc<dyn ArchiveFormat>],
                ArchivePool::new(16 * 1024 * 1024, 16 * 1024 * 1024),
                0xC002,
            );

            let ctx = IoCtx::default();
            let list = unpack
                .list(&ctx, VfsPathRef::from_canonical("Movie/ending.usm").unwrap(), None)
                .await
                .unwrap();
            let mut names: Vec<String> = list.iter().map(|m| m.canonical_name.to_string()).collect();
            names.sort();
            assert_eq!(names, vec!["audio_0.adx", "video.ivf"]);

            let vid_meta = unpack
                .lookup(
                    &ctx,
                    VfsPathRef::from_canonical("Movie/ending.usm/video.ivf").unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(vid_meta.attr("video.width"), Some("1920"));
            assert_eq!(vid_meta.attr("video.height"), Some("1080"));
            assert_eq!(vid_meta.attr("video.fps"), Some("30000/1001"));
            assert_eq!(vid_meta.attr("video.codec"), Some("vp9"));

            let (_, vid_plan) = unpack
                .open_read(
                    &ctx,
                    VfsPathRef::from_canonical("Movie/ending.usm/video.ivf").unwrap(),
                )
                .await
                .unwrap();
            let full_vid = BlobExecutor::read_owned(&vid_plan, &ctx, 0, expected_ivf.len())
                .await
                .unwrap();
            assert_eq!(&full_vid[..], &expected_ivf[..]);

            // Cross-extent random seek right across boundary 64!
            let cross = BlobExecutor::read_owned(&vid_plan, &ctx, 50, 30)
                .await
                .unwrap();
            assert_eq!(&cross[..], &expected_ivf[50..80]);

            let (_, aud_plan) = unpack
                .open_read(
                    &ctx,
                    VfsPathRef::from_canonical("Movie/ending.usm/audio_0.adx").unwrap(),
                )
                .await
                .unwrap();
            let full_aud = BlobExecutor::read_owned(&aud_plan, &ctx, 0, expected_adx.len())
                .await
                .unwrap();
            assert_eq!(&full_aud[..], &expected_adx[..]);
        });
    }

    #[test]
    fn vp9_usm_key_auto_recovery_recovers_exact_56bit_key_and_ignores_plaintext() {
        let secret_key: u64 = 0x00D1_2878_882C_F6BF;
        let masks = UsmMasks::from_key(secret_key);
        let mut rng: u64 = 0x1234_5678_9ABC_DEF0;
        let mut next_u8 = || -> u8 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            (rng >> 33) as u8
        };

        let mut plain_kfs = Vec::new();
        let mut enc_kfs = Vec::new();
        for _ in 0..32 {
            let mut chunk = [0u8; 0x400];
            chunk[12] = 0x82; // VP9 keyframe
            // Simulate VP9 boolean probability header 1-bit bias (~70% 1s) in [0x40..0xC0]
            for b in &mut chunk[0x40..0xC0] {
                let mut v = 0u8;
                for bit in 0..8 {
                    if (next_u8() % 10) < 7 {
                        v |= 1 << bit;
                    }
                }
                *b = v;
            }
            // High-entropy tile payload in [0xC0..]
            for b in &mut chunk[0xC0..] {
                *b = next_u8();
            }
            let mut plain_sample = [0u8; 0x200];
            plain_sample.copy_from_slice(&chunk[..0x200]);
            plain_kfs.push(plain_sample);

            encrypt_video_chunk_for_test(&masks, &mut chunk);
            let mut enc_sample = [0u8; 0x200];
            enc_sample.copy_from_slice(&chunk[..0x200]);
            enc_kfs.push(enc_sample);
        }

        // Plaintext VP9 must NOT trigger false-positive encryption detection
        assert!(!is_vp9_usm_encrypted(&plain_kfs));
        assert_eq!(recover_vp9_usm_key(&plain_kfs), None);

        // Encrypted VP9 must recover the EXACT 56-bit key!
        assert!(is_vp9_usm_encrypted(&enc_kfs));
        assert_eq!(recover_vp9_usm_key(&enc_kfs), Some(secret_key));

        // Verify ADX `@SFA` audio encryption detector distinguishes encrypted vs plaintext `[0x140..]`
        let mut adx_hdr = vec![0u8; 288];
        adx_hdr[0..2].copy_from_slice(&[0x80, 0x00]);
        adx_hdr[2..4].copy_from_slice(&284u16.to_be_bytes()); // data_off = 288
        adx_hdr[4] = 3;
        adx_hdr[5] = 18;
        adx_hdr[6] = 4;
        adx_hdr[7] = 2;
        adx_hdr[282..288].copy_from_slice(b"(c)CRI");

        // Plaintext 1800-byte @SFA chunk (100 valid 18-byte ADX blocks, scales < 0x2000)
        let mut plain_sfa = vec![0u8; 1800];
        for blk in 0..100 {
            let off = blk * 18;
            let sc = (0x0100u16 + blk as u16).to_be_bytes();
            plain_sfa[off] = sc[0];
            plain_sfa[off + 1] = sc[1];
        }
        let mut enc_sfa = plain_sfa.clone();
        masks.decrypt_audio_chunk(&mut enc_sfa); // symmetric XOR

        assert!(!detect_audio_encrypted(
            &adx_hdr,
            &[(288, plain_sfa[..0x300].to_vec())],
            &masks
        ));
        assert!(detect_audio_encrypted(
            &adx_hdr,
            &[(288, enc_sfa[..0x300].to_vec())],
            &masks
        ));

        // End-to-end UnpackNode test: zero-config encrypted VP9 + encrypted ADX @SFA
        // (288-byte plaintext ADX header chunk + 1800-byte encrypted payload chunk),
        // including random mid-chunk seeks straddling the 0x140 encryption boundary.
        futures_lite::future::block_on(async {
            let mut ivf_hdr = b"DKIF\x00\x00\x20\x00VP90".to_vec();
            ivf_hdr.resize(32, 0);

            let mut usm = Vec::new();
            push_usm_chunk(&mut usm, b"CRID", 0, 1, 0, b"CRID_HDR");
            push_usm_chunk(&mut usm, b"@SFV", 0, 0, 3000, &ivf_hdr);
            push_usm_chunk(&mut usm, b"@SFA", 0, 0, 0, &adx_hdr);
            for (i, plain_kf) in plain_kfs.iter().enumerate() {
                let mut kf_chunk = [0u8; 0x400];
                kf_chunk[..0x200].copy_from_slice(plain_kf);
                encrypt_video_chunk_for_test(&masks, &mut kf_chunk);
                push_usm_chunk(&mut usm, b"@SFV", 0, 0, 3000, &kf_chunk);
                if i < 2 {
                    push_usm_chunk(&mut usm, b"@SFA", 0, 0, 0, &enc_sfa);
                }
            }

            let mut expected_adx = adx_hdr.clone();
            expected_adx.extend_from_slice(&plain_sfa);
            expected_adx.extend_from_slice(&plain_sfa);

            let mem = Arc::new(MemFs::new(0xC011));
            mem.state()
                .insert_file(VfsPathRef::from_canonical("opening.usm").unwrap(), usm)
                .unwrap();

            let unpack = UnpackNode::new(
                mem,
                vec![Arc::new(CriUsmFormat) as Arc<dyn ArchiveFormat>],
                ArchivePool::new(16 * 1024 * 1024, 16 * 1024 * 1024),
                0xC012,
            );
            let ctx = IoCtx::default();
            let (_, aud_plan) = unpack
                .open_read(&ctx, VfsPathRef::from_canonical("opening.usm/audio_0.adx").unwrap())
                .await
                .unwrap();

            let full = BlobExecutor::read_owned(&aud_plan, &ctx, 0, expected_adx.len())
                .await
                .unwrap();
            assert_eq!(&full[..], &expected_adx[..]);

            // Random seek right across 288 + 0x140 (the plaintext-to-masked boundary inside @SFA #1)
            let mid_off = 288 + 0x130;
            let mid = BlobExecutor::read_owned(&aud_plan, &ctx, mid_off as u64, 0x40)
                .await
                .unwrap();
            assert_eq!(&mid[..], &expected_adx[mid_off..mid_off + 0x40]);
        });
    }
}
