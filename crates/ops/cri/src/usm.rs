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
            m2[slot] = *b ^ m1[slot];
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
    let masks = key.map(UsmMasks::from_key);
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
                    let want = payload_len.min(0x300) as usize;
                    let mut sample = vec![0u8; want];
                    if scanner.read_exact_at(payload_off, &mut sample)? {
                        acc.first_chunk_sample = Some(sample);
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

    for ((kind, chno), acc) in streams {
        if acc.total_size == 0 || acc.extents.is_empty() {
            continue;
        }
        let sample_raw = acc.first_chunk_sample.as_deref().unwrap_or(&[]);

        let (decrypt, probed_sample): (ChunkDecrypt, Vec<u8>) = match (kind, masks) {
            (StreamKind::Video | StreamKind::Alpha, Some(m)) => {
                // Only apply video mask when plaintext does NOT already look like IVF/H264/MPEG2
                if looks_like_ivf(sample_raw)
                    || looks_like_h264(sample_raw)
                    || looks_like_mpeg2(sample_raw)
                {
                    (ChunkDecrypt::None, sample_raw.to_vec())
                } else {
                    let mut dec = sample_raw.to_vec();
                    m.decrypt_video_chunk(&mut dec);
                    (ChunkDecrypt::Video(m), dec)
                }
            }
            (StreamKind::Audio, Some(m)) => match audio_mode {
                AudioDecryptMode::ForceOff => (ChunkDecrypt::None, sample_raw.to_vec()),
                AudioDecryptMode::ForceOn => {
                    let mut dec = sample_raw.to_vec();
                    m.decrypt_audio_chunk(&mut dec);
                    (ChunkDecrypt::Audio(m), dec)
                }
                AudioDecryptMode::Auto => {
                    if looks_like_adx(sample_raw) || looks_like_hca(sample_raw) {
                        (ChunkDecrypt::None, sample_raw.to_vec())
                    } else {
                        let mut dec = sample_raw.to_vec();
                        m.decrypt_audio_chunk(&mut dec);
                        (ChunkDecrypt::Audio(m), dec)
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
                key: "key".to_string(),
                label: "USM decryption key".to_string(),
                description: "Optional 64-bit CRI Sofdec2 USM decryption key (hex 0x... or decimal). Leave empty for unencrypted .usm files.".to_string(),
                default: String::new(),
                choices: Vec::new(),
            },
            FormatOptionSpec {
                key: "decrypt_audio".to_string(),
                label: "Decrypt USM audio".to_string(),
                description: "Whether to apply USM audio XOR mask to @SFA chunks when a key is set (auto detects plaintext ADX/HCA headers).".to_string(),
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
                "key" => {
                    let _ = parse_usm_key(v)?;
                }
                "decrypt_audio" => {
                    let _ = parse_audio_decrypt_mode(Some(v.as_str()))?;
                }
                other => {
                    return Err(format!(
                        "format 'cri_usm' does not recognize format_options key '{other}' (expected 'key' or 'decrypt_audio')"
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
        // Second pass encrypts body[0x100..] using m2 rolling on plaintext
        for (idx, b) in body[0x100..].iter_mut().enumerate() {
            let slot = idx & 0x1F;
            let plain = *b;
            *b = plain ^ m2[slot];
            m2[slot] = plain ^ masks.video_mask1[slot];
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
}
