//! Clean-room EBML / Matroska v4 wire primitives and zero-copy virtual `.mkv` layout builder.
//!
//! Produces spec-compliant seekable Matroska streams (`EBML` + `Segment` + `SeekHead` + `Info` +
//! `Tracks` + interleaved `Cluster`/`SimpleBlock` + `Cues`) where video frames (IVF VP9/VP8/AV1
//! or H.264 Annex-B -> AVCC) and 16-bit PCM WAV audio packets are referenced directly via
//! O(log N) extent pieces without buffering media payloads in RAM.

use std::sync::Arc;

use anymount_core::{
    BlobExecutor, BlobPlan, BlobReader, IoCtx, LogicalRange, MaybeAsync, VfsError, VfsErrorKind,
    VfsResult,
};
use bytes::{Bytes, BytesMut};

// --- EBML / Matroska Element IDs ---
const ID_EBML: u32 = 0x1A45_DFA3;
const ID_EBML_VERSION: u32 = 0x4286;
const ID_EBML_READ_VERSION: u32 = 0x42F7;
const ID_EBML_MAX_ID_LEN: u32 = 0x42F2;
const ID_EBML_MAX_SIZE_LEN: u32 = 0x42F3;
const ID_DOC_TYPE: u32 = 0x4282;
const ID_DOC_TYPE_VERSION: u32 = 0x4287;
const ID_DOC_TYPE_READ_VERSION: u32 = 0x4285;

const ID_SEGMENT: u32 = 0x1853_8067;
const ID_SEEK_HEAD: u32 = 0x114D_9B74;
const ID_SEEK: u32 = 0x4DBB;
const ID_SEEK_ID: u32 = 0x53AB;
const ID_SEEK_POSITION: u32 = 0x53AC;

const ID_INFO: u32 = 0x1549_A966;
const ID_TIMESTAMP_SCALE: u32 = 0x002A_D7B1;
const ID_DURATION: u32 = 0x4489;
const ID_MUXING_APP: u32 = 0x4D80;
const ID_WRITING_APP: u32 = 0x5741;

const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_UID: u32 = 0x73C5;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_FLAG_LACING: u32 = 0x9C;
const ID_DEFAULT_DURATION: u32 = 0x0023_E383;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;

const ID_VIDEO: u32 = 0xE0;
const ID_PIXEL_WIDTH: u32 = 0xB0;
const ID_PIXEL_HEIGHT: u32 = 0xBA;

const ID_AUDIO: u32 = 0xE1;
const ID_SAMPLING_FREQUENCY: u32 = 0xB5;
const ID_CHANNELS: u32 = 0x9F;
const ID_BIT_DEPTH: u32 = 0x6264;

const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_TIMESTAMP: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;

const ID_CUES: u32 = 0x1C53_BB6B;
const ID_CUE_POINT: u32 = 0xBB;
const ID_CUE_TIME: u32 = 0xB3;
const ID_CUE_TRACK_POSITIONS: u32 = 0xB7;
const ID_CUE_TRACK: u32 = 0xF7;
const ID_CUE_CLUSTER_POSITION: u32 = 0xF1;

const TIMESTAMP_SCALE_NS: u64 = 1_000_000; // 1 ms ticks
const AUDIO_PACKET_MS: u64 = 20;
const MAX_VIDEO_FRAMES: usize = 500_000;
const SCAN_BUF_BYTES: usize = 64 * 1024;

// --- EBML encoding helpers ---

fn push_ebml_id(out: &mut Vec<u8>, id: u32) {
    if id <= 0xFF {
        out.push(id as u8);
    } else if id <= 0xFFFF {
        out.extend_from_slice(&(id as u16).to_be_bytes());
    } else if id <= 0xFF_FFFF {
        let b = id.to_be_bytes();
        out.extend_from_slice(&b[1..4]);
    } else {
        out.extend_from_slice(&id.to_be_bytes());
    }
}

fn push_vint_size(out: &mut Vec<u8>, val: u64) {
    if val < 0x7F {
        out.push(0x80 | val as u8);
    } else if val < 0x3FFF {
        let v = 0x4000u16 | val as u16;
        out.extend_from_slice(&v.to_be_bytes());
    } else if val < 0x1F_FFFF {
        let v = 0x0020_0000u32 | val as u32;
        let b = v.to_be_bytes();
        out.extend_from_slice(&b[1..4]);
    } else if val < 0x0FFF_FFFF {
        let v = 0x1000_0000u32 | val as u32;
        out.extend_from_slice(&v.to_be_bytes());
    } else {
        push_vint_size_fixed8(out, val);
    }
}

fn push_vint_size_fixed8(out: &mut Vec<u8>, val: u64) {
    let v = 0x0100_0000_0000_0000u64 | (val & 0x00FF_FFFF_FFFF_FFFF);
    out.extend_from_slice(&v.to_be_bytes());
}

fn encode_uint_minimal(val: u64) -> Vec<u8> {
    if val == 0 {
        return vec![0];
    }
    let bytes = val.to_be_bytes();
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    bytes[first..].to_vec()
}

fn push_elem_bytes(out: &mut Vec<u8>, id: u32, payload: &[u8]) {
    push_ebml_id(out, id);
    push_vint_size(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

fn push_elem_uint(out: &mut Vec<u8>, id: u32, val: u64) {
    let enc = encode_uint_minimal(val);
    push_elem_bytes(out, id, &enc);
}

fn push_elem_uint_fixed8(out: &mut Vec<u8>, id: u32, val: u64) {
    push_elem_bytes(out, id, &val.to_be_bytes());
}

fn push_elem_f64(out: &mut Vec<u8>, id: u32, val: f64) {
    push_elem_bytes(out, id, &val.to_be_bytes());
}

fn push_elem_str(out: &mut Vec<u8>, id: u32, s: &str) {
    push_elem_bytes(out, id, s.as_bytes());
}

fn vint_size_len(val: u64) -> usize {
    if val < 0x7F {
        1
    } else if val < 0x3FFF {
        2
    } else if val < 0x1F_FFFF {
        3
    } else if val < 0x0FFF_FFFF {
        4
    } else {
        8
    }
}

// --- Zero-copy piece representation ---

#[derive(Debug, Clone, Copy)]
enum PieceSource {
    /// Slice inside [`MkvIndex::arena`] (EBML headers, Cluster/SimpleBlock headers, AVCC lengths, Cues).
    Arena { off: u32, len: u32 },
    /// Slice inside `upstreams[track]` (video frame payload or WAV PCM slice).
    Upstream { track: u8, src_off: u64, len: u32 },
}

#[derive(Debug, Clone, Copy)]
struct MkvPiece {
    /// Exclusive end byte offset in the virtual `.mkv` file.
    virt_end: u64,
    src: PieceSource,
}

/// Cached immutable virtual Matroska index (zero media payload bytes buffered!).
#[derive(Debug, Clone)]
pub(crate) struct MkvIndex {
    arena: Bytes,
    pieces: Arc<[MkvPiece]>,
    pub(crate) total_size: u64,
}

impl MkvIndex {
    pub(crate) fn to_blob_plan(&self, upstreams: Vec<BlobPlan>) -> BlobPlan {
        let reader = Arc::new(MkvBlobReader {
            arena: self.arena.clone(),
            pieces: Arc::clone(&self.pieces),
            upstreams: Arc::from(upstreams),
            total_size: self.total_size,
        });
        BlobPlan::from_reader(reader, LogicalRange::exact(0, self.total_size))
    }
}

#[derive(Debug)]
struct MkvBlobReader {
    arena: Bytes,
    pieces: Arc<[MkvPiece]>,
    upstreams: Arc<[BlobPlan]>,
    total_size: u64,
}

impl BlobReader for MkvBlobReader {
    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
        if offset >= self.total_size || len == 0 {
            return MaybeAsync::ready(Ok(Bytes::new()));
        }
        let max_len = (self.total_size - offset).min(len as u64) as usize;
        let first_idx = self.pieces.partition_point(|p| p.virt_end <= offset);
        if first_idx >= self.pieces.len() {
            return MaybeAsync::ready(Ok(Bytes::new()));
        }

        // Fast zero-copy path for reads completely inside a single piece
        let first = self.pieces[first_idx];
        let (first_len, is_arena_hit) = match first.src {
            PieceSource::Arena { off, len } => (len, Some(off)),
            PieceSource::Upstream { len, .. } => (len, None),
        };
        let first_start = first.virt_end - u64::from(first_len);
        let skip = (offset - first_start) as usize;
        let avail = (first_len as usize).saturating_sub(skip);
        if max_len <= avail {
            if let Some(arena_off) = is_arena_hit {
                let s = arena_off as usize + skip;
                return MaybeAsync::ready(Ok(self.arena.slice(s..s + max_len)));
            }
            if let PieceSource::Upstream { track, src_off, .. } = first.src {
                return BlobExecutor::read_owned(
                    &self.upstreams[track as usize],
                    ctx,
                    src_off + skip as u64,
                    max_len,
                );
            }
        }

        let arena = self.arena.clone();
        let pieces = Arc::clone(&self.pieces);
        let upstreams = Arc::clone(&self.upstreams);
        let ctx = ctx.clone();

        MaybeAsync::pending(async move {
            let mut out = BytesMut::with_capacity(max_len);
            let mut cur_off = offset;
            let mut rem = max_len;
            let mut idx = first_idx;

            while rem > 0 && idx < pieces.len() {
                ctx.cancel.check()?;
                let p = pieces[idx];
                let plen = match p.src {
                    PieceSource::Arena { len, .. } | PieceSource::Upstream { len, .. } => len,
                };
                let pstart = p.virt_end - u64::from(plen);
                let skip = cur_off.saturating_sub(pstart) as usize;
                let take = ((plen as usize).saturating_sub(skip)).min(rem);
                if take == 0 {
                    idx += 1;
                    continue;
                }
                match p.src {
                    PieceSource::Arena { off, .. } => {
                        let s = off as usize + skip;
                        out.extend_from_slice(&arena[s..s + take]);
                        cur_off += take as u64;
                        rem -= take;
                    }
                    PieceSource::Upstream { track, src_off, .. } => {
                        let got = BlobExecutor::read_owned(
                            &upstreams[track as usize],
                            &ctx,
                            src_off + skip as u64,
                            take,
                        )
                        .await?;
                        out.extend_from_slice(&got);
                        let n = got.len();
                        cur_off += n as u64;
                        rem = rem.saturating_sub(n);
                        if n < take {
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

// --- Input track descriptors & parsers ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VideoInputKind {
    Ivf,
    H264AnnexB,
}

#[derive(Debug, Clone)]
pub(crate) struct VideoTrackInput {
    pub(crate) kind: VideoInputKind,
    pub(crate) plan: BlobPlan,
    pub(crate) size: u64,
    pub(crate) attr_width: Option<u32>,
    pub(crate) attr_height: Option<u32>,
    pub(crate) attr_fps: Option<(u32, u32)>,
}

#[derive(Debug, Clone)]
pub(crate) struct AudioTrackInput {
    pub(crate) plan: BlobPlan,
    pub(crate) size: u64,
}

struct ParsedVideoFrame {
    pts_ms: u64,
    keyframe: bool,
    /// For IVF: 1 raw slice; for H.264 AVCC: 1..K NAL slices each prefixed by 4-byte BE length.
    slices: Vec<(u64, u32)>,
    avcc_length_prefix: bool,
}

struct ParsedVideoTrack {
    codec_id: &'static str,
    codec_private: Option<Vec<u8>>,
    width: u32,
    height: u32,
    default_duration_ns: Option<u64>,
    frames: Vec<ParsedVideoFrame>,
    duration_ms: u64,
}

struct ParsedWavAudio {
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
    data_offset: u64,
    data_len: u64,
    duration_ms: u64,
}

struct PlanBufReader<'a> {
    plan: &'a BlobPlan,
    ctx: &'a IoCtx,
    size: u64,
    buf: Vec<u8>,
    buf_start: u64,
    buf_len: usize,
}

impl<'a> PlanBufReader<'a> {
    fn new(plan: &'a BlobPlan, ctx: &'a IoCtx, size: u64) -> Self {
        Self {
            plan,
            ctx,
            size,
            buf: vec![0u8; SCAN_BUF_BYTES],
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
        let buf_end = self.buf_start + self.buf_len as u64;
        if offset >= self.buf_start && end <= buf_end {
            let rel = (offset - self.buf_start) as usize;
            dst.copy_from_slice(&self.buf[rel..rel + dst.len()]);
            return Ok(true);
        }
        if dst.len() <= self.buf.len() / 2 {
            let want = (self.size - offset).min(self.buf.len() as u64) as usize;
            let got = read_plan_sync_full(self.plan, self.ctx, offset, &mut self.buf[..want])?;
            self.buf_start = offset;
            self.buf_len = got;
            if got < dst.len() {
                return Ok(false);
            }
            dst.copy_from_slice(&self.buf[..dst.len()]);
            return Ok(true);
        }
        let got = read_plan_sync_full(self.plan, self.ctx, offset, dst)?;
        Ok(got == dst.len())
    }
}

fn read_plan_sync_full(
    plan: &BlobPlan,
    ctx: &IoCtx,
    offset: u64,
    dst: &mut [u8],
) -> VfsResult<usize> {
    let mut filled = 0usize;
    while filled < dst.len() {
        ctx.cancel.check()?;
        let want = dst.len() - filled;
        let chunk = match BlobExecutor::read_owned(plan, ctx, offset + filled as u64, want)
            .try_into_ready()
        {
            Ok(res) => res?,
            Err(fut) => futures_lite::future::block_on(fut)?,
        };
        if chunk.is_empty() {
            break;
        }
        let n = chunk.len().min(want);
        dst[filled..filled + n].copy_from_slice(&chunk[..n]);
        filled += n;
    }
    Ok(filled)
}

fn parse_ivf_track(input: &VideoTrackInput, ctx: &IoCtx) -> VfsResult<ParsedVideoTrack> {
    let mut reader = PlanBufReader::new(&input.plan, ctx, input.size);
    let mut hdr = [0u8; 32];
    if !reader.read_exact_at(0, &mut hdr)? || &hdr[0..4] != b"DKIF" {
        return Err(VfsError::corrupt_archive("invalid IVF header (missing DKIF)"));
    }
    let hdr_len = u16::from_le_bytes([hdr[6], hdr[7]]) as u64;
    let fourcc = &hdr[8..12];
    let codec_id: &'static str = match fourcc {
        b"VP90" => "V_VP9",
        b"VP80" => "V_VP8",
        b"AV01" => "V_AV1",
        _ => {
            return Err(VfsError::corrupt_archive(format!(
                "unsupported IVF FourCC {:?}",
                String::from_utf8_lossy(fourcc)
            )));
        }
    };
    let width = u32::from(u16::from_le_bytes([hdr[12], hdr[13]]));
    let height = u32::from(u16::from_le_bytes([hdr[14], hdr[15]]));
    let tb_den = u32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]).max(1);
    let tb_num = u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]).max(1);

    let (fps_num, fps_den) = input.attr_fps.unwrap_or((tb_den, tb_num));
    let default_duration_ns = if fps_num > 0 {
        Some((1_000_000_000u128 * u128::from(fps_den) / u128::from(fps_num)) as u64)
    } else {
        None
    };

    let mut pos = hdr_len.max(32);
    let mut frames = Vec::new();
    let mut fhdr = [0u8; 13]; // 12B IVF frame header + 1st payload byte for keyframe check

    while pos + 12 <= input.size {
        ctx.cancel.check()?;
        if frames.len() >= MAX_VIDEO_FRAMES {
            break;
        }
        let read_13 = pos + 13 <= input.size;
        let got_ok = if read_13 {
            reader.read_exact_at(pos, &mut fhdr)?
        } else {
            reader.read_exact_at(pos, &mut fhdr[..12])?
        };
        if !got_ok {
            break;
        }
        let frame_size = u32::from_le_bytes([fhdr[0], fhdr[1], fhdr[2], fhdr[3]]);
        let pts = u64::from_le_bytes([
            fhdr[4], fhdr[5], fhdr[6], fhdr[7], fhdr[8], fhdr[9], fhdr[10], fhdr[11],
        ]);
        let payload_off = pos + 12;
        let Some(next_pos) = payload_off.checked_add(u64::from(frame_size)) else {
            break;
        };
        if next_pos > input.size {
            break;
        }
        if frame_size > 0 {
            let b0 = if read_13 { fhdr[12] } else { 0 };
            let keyframe = match codec_id {
                "V_VP9" => {
                    let profile = ((b0 >> 4) & 1) | (((b0 >> 5) & 1) << 1);
                    if profile == 3 {
                        ((b0 >> 1) & 1) == 0
                    } else {
                        ((b0 >> 2) & 1) == 0
                    }
                }
                "V_VP8" => (b0 & 1) == 0,
                _ => frames.is_empty(),
            };
            let pts_ms =
                ((u128::from(pts) * u128::from(tb_num) * 1000) / u128::from(tb_den)) as u64;
            frames.push(ParsedVideoFrame {
                pts_ms,
                keyframe,
                slices: vec![(payload_off, frame_size)],
                avcc_length_prefix: false,
            });
        }
        pos = next_pos;
    }

    if frames.is_empty() {
        return Err(VfsError::corrupt_archive("IVF track contains no frames"));
    }
    let frame_step_ms = default_duration_ns.unwrap_or(33_366_667) / 1_000_000;
    let duration_ms = frames
        .last()
        .map(|f| f.pts_ms + frame_step_ms.max(1))
        .unwrap_or(0);

    Ok(ParsedVideoTrack {
        codec_id,
        codec_private: None,
        width: if width > 0 {
            width
        } else {
            input.attr_width.unwrap_or(1920)
        },
        height: if height > 0 {
            height
        } else {
            input.attr_height.unwrap_or(1080)
        },
        default_duration_ns,
        frames,
        duration_ms,
    })
}

/// Scans an H.264 Annex-B elementary stream into AVCC access units (zero-copy NAL payload refs)
/// and synthesizes the `avcC` (`AVCDecoderConfigurationRecord`) `CodecPrivate` from SPS + PPS.
fn parse_h264_annexb_track(
    input: &VideoTrackInput,
    fallback_fps: (u32, u32),
    ctx: &IoCtx,
) -> VfsResult<ParsedVideoTrack> {
    let (fps_num, fps_den) = input.attr_fps.unwrap_or(fallback_fps);
    let fps_num = fps_num.max(1);
    let fps_den = fps_den.max(1);
    let default_duration_ns =
        (1_000_000_000u128 * u128::from(fps_den) / u128::from(fps_num)) as u64;

    // Stream-scan for Annex-B start codes (00 00 01 / 00 00 00 01) in 64 KiB windows
    let mut nal_spans: Vec<(u64, u32, u8)> = Vec::new(); // (payload_off, payload_len, nal_type)
    let mut buf = vec![0u8; SCAN_BUF_BYTES + 4];
    let mut file_pos = 0u64;
    let mut carry = 0usize;
    let mut cur_nal_start: Option<(u64, u8)> = None;

    while file_pos < input.size {
        ctx.cancel.check()?;
        let to_read = (input.size - file_pos).min(SCAN_BUF_BYTES as u64) as usize;
        let got = read_plan_sync_full(
            &input.plan,
            ctx,
            file_pos,
            &mut buf[carry..carry + to_read],
        )?;
        if got == 0 {
            break;
        }
        let total = carry + got;
        let base_off = file_pos - carry as u64;
        let limit = if file_pos + got as u64 >= input.size {
            total
        } else {
            total.saturating_sub(4)
        };

        let mut i = 0usize;
        while i + 3 <= limit {
            let sc_len = if i + 4 <= total
                && buf[i] == 0
                && buf[i + 1] == 0
                && buf[i + 2] == 0
                && buf[i + 3] == 1
            {
                4
            } else if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
                3
            } else {
                i += 1;
                continue;
            };
            let sc_file_off = base_off + i as u64;
            if let Some((prev_start, prev_ty)) = cur_nal_start.take()
                && sc_file_off > prev_start
            {
                let len = (sc_file_off - prev_start) as u32;
                nal_spans.push((prev_start, len, prev_ty));
            }
            let nal_pos = i + sc_len;
            if nal_pos < total {
                cur_nal_start = Some((base_off + nal_pos as u64, buf[nal_pos] & 0x1F));
            } else if base_off + (nal_pos as u64) < input.size {
                let mut b = [0u8; 1];
                if read_plan_sync_full(&input.plan, ctx, base_off + nal_pos as u64, &mut b)? == 1 {
                    cur_nal_start = Some((base_off + nal_pos as u64, b[0] & 0x1F));
                }
            }
            i += sc_len;
        }

        file_pos += got as u64;
        if file_pos < input.size && total >= 4 {
            buf.copy_within(total - 4..total, 0);
            carry = 4;
        } else {
            carry = 0;
        }
    }
    if let Some((prev_start, prev_ty)) = cur_nal_start
        && input.size > prev_start
    {
        nal_spans.push((prev_start, (input.size - prev_start) as u32, prev_ty));
    }

    if nal_spans.is_empty() {
        return Err(VfsError::corrupt_archive("H.264 stream contains no NAL units"));
    }

    // Extract first SPS (type 7) and PPS (type 8) for `avcC` CodecPrivate
    let mut sps_bytes: Option<Vec<u8>> = None;
    let mut pps_bytes: Option<Vec<u8>> = None;
    for &(off, len, ty) in &nal_spans {
        if ty == 7 && sps_bytes.is_none() && (4..=4096).contains(&len) {
            let mut v = vec![0u8; len as usize];
            if read_plan_sync_full(&input.plan, ctx, off, &mut v)? == len as usize {
                sps_bytes = Some(v);
            }
        } else if ty == 8 && pps_bytes.is_none() && (2..=4096).contains(&len) {
            let mut v = vec![0u8; len as usize];
            if read_plan_sync_full(&input.plan, ctx, off, &mut v)? == len as usize {
                pps_bytes = Some(v);
            }
        }
        if sps_bytes.is_some() && pps_bytes.is_some() {
            break;
        }
    }

    let codec_private = match (&sps_bytes, &pps_bytes) {
        (Some(sps), Some(pps)) if sps.len() >= 4 => {
            let mut avcc = Vec::with_capacity(11 + sps.len() + pps.len());
            avcc.push(1); // configurationVersion
            avcc.push(sps[1]); // AVCProfileIndication
            avcc.push(sps[2]); // profile_compatibility
            avcc.push(sps[3]); // AVCLevelIndication
            avcc.push(0xFF); // 4-byte lengthSizeMinusOne = 3
            avcc.push(0xE1); // 1 SPS
            avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
            avcc.extend_from_slice(sps);
            avcc.push(1); // 1 PPS
            avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
            avcc.extend_from_slice(pps);
            Some(avcc)
        }
        _ => None,
    };

    // Group NAL units into access units (each VCL slice type 1 or 5 closes/forms a frame)
    let mut frames: Vec<ParsedVideoFrame> = Vec::new();
    let mut cur_slices: Vec<(u64, u32)> = Vec::new();
    let mut cur_has_vcl = false;
    let mut cur_key = false;

    for (off, len, ty) in nal_spans {
        let is_vcl = ty == 1 || ty == 5;
        let starts_new_au = cur_has_vcl && matches!(ty, 1 | 5 | 6 | 7 | 8 | 9);
        if starts_new_au {
            let idx = frames.len() as u64;
            let pts_ms =
                ((u128::from(idx) * u128::from(fps_den) * 1000) / u128::from(fps_num)) as u64;
            frames.push(ParsedVideoFrame {
                pts_ms,
                keyframe: cur_key,
                slices: std::mem::take(&mut cur_slices),
                avcc_length_prefix: true,
            });
            cur_has_vcl = false;
            cur_key = false;
        }
        if ty == 9 {
            continue; // skip AUD delimiter in AVCC
        }
        cur_slices.push((off, len));
        if is_vcl {
            cur_has_vcl = true;
            if ty == 5 {
                cur_key = true;
            }
        }
    }
    if cur_has_vcl && !cur_slices.is_empty() {
        let idx = frames.len() as u64;
        let pts_ms = ((u128::from(idx) * u128::from(fps_den) * 1000) / u128::from(fps_num)) as u64;
        frames.push(ParsedVideoFrame {
            pts_ms,
            keyframe: cur_key,
            slices: cur_slices,
            avcc_length_prefix: true,
        });
    }

    if frames.is_empty() {
        return Err(VfsError::corrupt_archive("H.264 stream contains no video frames"));
    }
    let frame_step_ms = default_duration_ns / 1_000_000;
    let duration_ms = frames
        .last()
        .map(|f| f.pts_ms + frame_step_ms.max(1))
        .unwrap_or(0);

    Ok(ParsedVideoTrack {
        codec_id: "V_MPEG4/ISO/AVC",
        codec_private,
        width: input.attr_width.unwrap_or(1920),
        height: input.attr_height.unwrap_or(1080),
        default_duration_ns: Some(default_duration_ns),
        frames,
        duration_ms,
    })
}

/// Parses a standard PCM WAV header (reads only up to 4 KiB; zero PCM bytes read!).
fn parse_wav_audio(input: &AudioTrackInput, ctx: &IoCtx) -> VfsResult<ParsedWavAudio> {
    let probe_len = input.size.min(4096) as usize;
    if probe_len < 44 {
        return Err(VfsError::corrupt_archive("WAV audio track too short"));
    }
    let mut buf = vec![0u8; probe_len];
    let got = read_plan_sync_full(&input.plan, ctx, 0, &mut buf)?;
    if got < 44 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WAVE" {
        return Err(VfsError::corrupt_archive("invalid RIFF/WAVE header"));
    }

    let mut pos = 12usize;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut bits_per_sample = 0u16;
    let mut data_offset = None;
    let mut data_len = 0u64;

    while pos + 8 <= got {
        let tag = &buf[pos..pos + 4];
        let csize = u32::from_le_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]) as u64;
        let body_off = pos + 8;
        if tag == b"fmt " && body_off + 16 <= got {
            let fmt_tag = u16::from_le_bytes([buf[body_off], buf[body_off + 1]]);
            if fmt_tag != 1 {
                return Err(VfsError::corrupt_archive(
                    "only uncompressed PCM WAV (format 1) is supported by mux_mkv",
                ));
            }
            channels = u16::from_le_bytes([buf[body_off + 2], buf[body_off + 3]]);
            sample_rate = u32::from_le_bytes([
                buf[body_off + 4],
                buf[body_off + 5],
                buf[body_off + 6],
                buf[body_off + 7],
            ]);
            bits_per_sample = u16::from_le_bytes([buf[body_off + 14], buf[body_off + 15]]);
        } else if tag == b"data" {
            data_offset = Some(body_off as u64);
            let avail = input.size.saturating_sub(body_off as u64);
            data_len = csize.min(avail);
            break;
        }
        let step = csize + (csize & 1);
        let Some(next) = (body_off as u64).checked_add(step) else {
            break;
        };
        if next >= got as u64 {
            break;
        }
        pos = next as usize;
    }

    let Some(data_offset) = data_offset else {
        return Err(VfsError::corrupt_archive("WAV missing data chunk"));
    };
    if channels == 0 || sample_rate == 0 || bits_per_sample != 16 {
        return Err(VfsError::corrupt_archive(
            "WAV track must be 16-bit PCM with valid sample rate and channels",
        ));
    }
    let byte_rate = u64::from(sample_rate) * u64::from(channels) * 2;
    let duration_ms = (data_len * 1000).checked_div(byte_rate).unwrap_or(0);

    Ok(ParsedWavAudio {
        channels,
        sample_rate,
        bits_per_sample,
        data_offset,
        data_len,
        duration_ms,
    })
}

// --- Full Matroska layout assembly ---

struct ScheduledBlock {
    pts_ms: u64,
    track_num: u8, // 1 = video, 2.. = audio
    upstream_idx: u8,
    keyframe: bool,
    slices: Vec<(u64, u32)>,
    avcc_length_prefix: bool,
}

impl ScheduledBlock {
    fn payload_len(&self) -> u64 {
        let mut total = 0u64;
        for &(_, len) in &self.slices {
            if self.avcc_length_prefix {
                total += 4;
            }
            total += u64::from(len);
        }
        total
    }
}

fn build_ebml_header() -> Vec<u8> {
    let mut body = Vec::with_capacity(48);
    push_elem_uint(&mut body, ID_EBML_VERSION, 1);
    push_elem_uint(&mut body, ID_EBML_READ_VERSION, 1);
    push_elem_uint(&mut body, ID_EBML_MAX_ID_LEN, 4);
    push_elem_uint(&mut body, ID_EBML_MAX_SIZE_LEN, 8);
    push_elem_str(&mut body, ID_DOC_TYPE, "matroska");
    push_elem_uint(&mut body, ID_DOC_TYPE_VERSION, 4);
    push_elem_uint(&mut body, ID_DOC_TYPE_READ_VERSION, 2);

    let mut out = Vec::with_capacity(body.len() + 8);
    push_elem_bytes(&mut out, ID_EBML, &body);
    out
}

fn build_seek_head(entries: &[(u32, u64)]) -> Vec<u8> {
    let mut body = Vec::with_capacity(entries.len() * 24);
    for &(target_id, seg_rel_pos) in entries {
        let mut seek_body = Vec::with_capacity(20);
        push_elem_bytes(&mut seek_body, ID_SEEK_ID, &target_id.to_be_bytes());
        push_elem_uint_fixed8(&mut seek_body, ID_SEEK_POSITION, seg_rel_pos);
        push_elem_bytes(&mut body, ID_SEEK, &seek_body);
    }
    let mut out = Vec::with_capacity(body.len() + 8);
    push_elem_bytes(&mut out, ID_SEEK_HEAD, &body);
    out
}

fn build_info(duration_ms: u64) -> Vec<u8> {
    let mut body = Vec::with_capacity(64);
    push_elem_uint(&mut body, ID_TIMESTAMP_SCALE, TIMESTAMP_SCALE_NS);
    push_elem_f64(&mut body, ID_DURATION, duration_ms as f64);
    push_elem_str(&mut body, ID_MUXING_APP, "AnyMount");
    push_elem_str(&mut body, ID_WRITING_APP, "AnyMount mux_mkv");

    let mut out = Vec::with_capacity(body.len() + 8);
    push_elem_bytes(&mut out, ID_INFO, &body);
    out
}

/// Builds a Windows `WAVEFORMATEX` (18 B for mono/stereo 16-bit PCM) or `WAVEFORMATEXTENSIBLE`
/// (40 B for multichannel) blob for Matroska `A_MS/ACM` `CodecPrivate`.
///
/// Why `A_MS/ACM` instead of `A_PCM/INT/LIT`? Windows Media Foundation's built-in Matroska source
/// (`mfmkvsrcsnk.dll`) has a bug when synthesizing `IMFMediaType` from `A_PCM/INT/LIT`: it computes
/// `MF_MT_AUDIO_AVG_BYTES_PER_SECOND = sample_rate * (bits_per_sample / 8)` without multiplying by
/// `channels`, so `MFCreateAudioRenderer` rejects stereo/multichannel PCM (`MF_E_INVALIDMEDIATYPE`
/// -> `MF_E_TOPO_CODEC_NOT_FOUND` `0xC00D5212`), leaving Windows Media Player silent. Declaring
/// standard `A_MS/ACM` (`wFormatTag = 0x0001 WAVE_FORMAT_PCM`) carries the exact `nAvgBytesPerSec`,
/// works natively in Windows Media Foundation (`S_OK`), and decodes identically as `pcm_s16le` in
/// FFmpeg, PotPlayer, VLC, and mpv.
fn build_pcm_waveformatex(channels: u16, sample_rate: u32, bits_per_sample: u16) -> Vec<u8> {
    let bytes_per_sample = (bits_per_sample / 8).max(1);
    let block_align = channels.saturating_mul(bytes_per_sample);
    let avg_bytes_per_sec = sample_rate.saturating_mul(u32::from(block_align));

    if channels <= 2 && bits_per_sample <= 16 {
        let mut out = Vec::with_capacity(18);
        out.extend_from_slice(&0x0001u16.to_le_bytes()); // WAVE_FORMAT_PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&avg_bytes_per_sec.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits_per_sample.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // cbSize = 0
        out
    } else {
        const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] = [
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38,
            0x9B, 0x71,
        ];
        let channel_mask: u32 = match channels {
            1 => 0x0004,
            2 => 0x0003,
            4 => 0x0033,
            6 => 0x003F,
            8 => 0x063F,
            n => (1u32 << u32::from(n.min(18))) - 1,
        };
        let mut out = Vec::with_capacity(40);
        out.extend_from_slice(&0xFFFEu16.to_le_bytes()); // WAVE_FORMAT_EXTENSIBLE
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&avg_bytes_per_sec.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits_per_sample.to_le_bytes());
        out.extend_from_slice(&22u16.to_le_bytes()); // cbSize = 22
        out.extend_from_slice(&bits_per_sample.to_le_bytes()); // wValidBitsPerSample
        out.extend_from_slice(&channel_mask.to_le_bytes());
        out.extend_from_slice(&KSDATAFORMAT_SUBTYPE_PCM);
        out
    }
}

fn build_tracks(video: &ParsedVideoTrack, audios: &[ParsedWavAudio]) -> Vec<u8> {
    let mut body = Vec::new();

    // Video track #1
    {
        let mut te = Vec::new();
        push_elem_uint(&mut te, ID_TRACK_NUMBER, 1);
        push_elem_uint(&mut te, ID_TRACK_UID, 1);
        push_elem_uint(&mut te, ID_TRACK_TYPE, 1); // video
        push_elem_uint(&mut te, ID_FLAG_LACING, 0);
        if let Some(dd) = video.default_duration_ns {
            push_elem_uint(&mut te, ID_DEFAULT_DURATION, dd);
        }
        push_elem_str(&mut te, ID_CODEC_ID, video.codec_id);
        if let Some(ref priv_data) = video.codec_private {
            push_elem_bytes(&mut te, ID_CODEC_PRIVATE, priv_data);
        }
        let mut vid = Vec::new();
        push_elem_uint(&mut vid, ID_PIXEL_WIDTH, u64::from(video.width));
        push_elem_uint(&mut vid, ID_PIXEL_HEIGHT, u64::from(video.height));
        push_elem_bytes(&mut te, ID_VIDEO, &vid);
        push_elem_bytes(&mut body, ID_TRACK_ENTRY, &te);
    }

    // Audio tracks #2..N
    for (idx, aud) in audios.iter().enumerate() {
        let track_num = (idx + 2) as u64;
        let wfx = build_pcm_waveformatex(aud.channels, aud.sample_rate, aud.bits_per_sample);
        let mut te = Vec::new();
        push_elem_uint(&mut te, ID_TRACK_NUMBER, track_num);
        push_elem_uint(&mut te, ID_TRACK_UID, track_num);
        push_elem_uint(&mut te, ID_TRACK_TYPE, 2); // audio
        push_elem_uint(&mut te, ID_FLAG_LACING, 0);
        push_elem_str(&mut te, ID_CODEC_ID, "A_MS/ACM");
        push_elem_bytes(&mut te, ID_CODEC_PRIVATE, &wfx);
        let mut a = Vec::new();
        push_elem_f64(&mut a, ID_SAMPLING_FREQUENCY, f64::from(aud.sample_rate));
        push_elem_uint(&mut a, ID_CHANNELS, u64::from(aud.channels));
        push_elem_uint(&mut a, ID_BIT_DEPTH, u64::from(aud.bits_per_sample));
        push_elem_bytes(&mut te, ID_AUDIO, &a);
        push_elem_bytes(&mut body, ID_TRACK_ENTRY, &te);
    }

    let mut out = Vec::with_capacity(body.len() + 8);
    push_elem_bytes(&mut out, ID_TRACKS, &body);
    out
}

fn build_cues(cue_points: &[(u64, u64)]) -> Vec<u8> {
    let mut body = Vec::with_capacity(cue_points.len() * 24);
    for &(pts_ms, cluster_seg_rel_pos) in cue_points {
        let mut pos_body = Vec::with_capacity(16);
        push_elem_uint(&mut pos_body, ID_CUE_TRACK, 1);
        push_elem_uint(&mut pos_body, ID_CUE_CLUSTER_POSITION, cluster_seg_rel_pos);

        let mut cp_body = Vec::with_capacity(24);
        push_elem_uint(&mut cp_body, ID_CUE_TIME, pts_ms);
        push_elem_bytes(&mut cp_body, ID_CUE_TRACK_POSITIONS, &pos_body);
        push_elem_bytes(&mut body, ID_CUE_POINT, &cp_body);
    }
    let mut out = Vec::with_capacity(body.len() + 8);
    push_elem_bytes(&mut out, ID_CUES, &body);
    out
}

/// Builds a complete seekable zero-copy [`MkvIndex`] from 1 video track + 0..N WAV audio tracks.
pub(crate) fn build_mkv_index(
    video_in: &VideoTrackInput,
    audio_ins: &[AudioTrackInput],
    fallback_fps: (u32, u32),
    cue_interval_ms: u64,
    ctx: &IoCtx,
) -> VfsResult<MkvIndex> {
    let video = match video_in.kind {
        VideoInputKind::Ivf => parse_ivf_track(video_in, ctx)?,
        VideoInputKind::H264AnnexB => parse_h264_annexb_track(video_in, fallback_fps, ctx)?,
    };

    let mut audios = Vec::with_capacity(audio_ins.len());
    for a in audio_ins {
        audios.push(parse_wav_audio(a, ctx)?);
    }

    let mut duration_ms = video.duration_ms;
    for a in &audios {
        duration_ms = duration_ms.max(a.duration_ms);
    }

    // Build chronological interleaved block schedule
    let mut blocks: Vec<ScheduledBlock> = Vec::with_capacity(video.frames.len() * 2);
    for f in video.frames.iter() {
        blocks.push(ScheduledBlock {
            pts_ms: f.pts_ms,
            track_num: 1,
            upstream_idx: 0,
            keyframe: f.keyframe,
            slices: f.slices.clone(),
            avcc_length_prefix: f.avcc_length_prefix,
        });
    }
    for (a_idx, a) in audios.iter().enumerate() {
        let frame_align = u64::from(a.channels) * 2;
        let samples_per_pkt = ((u64::from(a.sample_rate) * AUDIO_PACKET_MS) / 1000).max(1);
        let bytes_per_pkt = samples_per_pkt * frame_align;
        let mut off = 0u64;
        let mut sample_pos = 0u64;
        while off < a.data_len {
            let take = (a.data_len - off).min(bytes_per_pkt);
            let pts_ms = (sample_pos * 1000) / u64::from(a.sample_rate);
            blocks.push(ScheduledBlock {
                pts_ms,
                track_num: (a_idx + 2) as u8,
                upstream_idx: (a_idx + 1) as u8,
                keyframe: true,
                slices: vec![(a.data_offset + off, take as u32)],
                avcc_length_prefix: false,
            });
            off += take;
            sample_pos += take / frame_align;
        }
    }
    // Stable sort by (pts_ms, track_num) so video precedes audio at identical timestamps
    blocks.sort_by_key(|b| (b.pts_ms, b.track_num));

    // Partition blocks into Clusters (split on video keyframes when >= cue_interval_ms, or hard cap 10s
    // so relative SimpleBlock timestamps always stay safely inside i16 range -32768..=32767!).
    let split_ms = cue_interval_ms.clamp(200, 10_000);
    let mut clusters: Vec<(u64, std::ops::Range<usize>)> = Vec::new();
    let mut c_start = 0usize;
    let mut c_ts = blocks.first().map(|b| b.pts_ms).unwrap_or(0);
    for (idx, b) in blocks.iter().enumerate() {
        if idx > c_start {
            let delta = b.pts_ms.saturating_sub(c_ts);
            let split_here =
                (b.track_num == 1 && b.keyframe && delta >= split_ms) || delta >= 10_000;
            if split_here {
                clusters.push((c_ts, c_start..idx));
                c_start = idx;
                c_ts = b.pts_ms;
            }
        }
    }
    if c_start < blocks.len() {
        clusters.push((c_ts, c_start..blocks.len()));
    }

    // Build fixed-size metadata sections
    let ebml_hdr = build_ebml_header();
    let info_bytes = build_info(duration_ms);
    let tracks_bytes = build_tracks(&video, &audios);
    // Placeholder SeekHead (4 fixed-8B entries -> exact constant length!)
    let placeholder_seek = build_seek_head(&[
        (ID_INFO, 0),
        (ID_TRACKS, 0),
        (ID_CLUSTER, 0),
        (ID_CUES, 0),
    ]);

    let info_pos = placeholder_seek.len() as u64;
    let tracks_pos = info_pos + info_bytes.len() as u64;
    let first_cluster_pos = tracks_pos + tracks_bytes.len() as u64;

    // Pre-reserve header arena & pieces list
    let mut arena = Vec::<u8>::with_capacity(
        ebml_hdr.len()
            + 12
            + placeholder_seek.len()
            + info_bytes.len()
            + tracks_bytes.len()
            + blocks.len() * 16
            + clusters.len() * 40,
    );
    let mut pieces: Vec<MkvPiece> = Vec::with_capacity(blocks.len() * 2 + 8);
    let mut virt_pos = 0u64;

    let push_arena_slice = |arena: &mut Vec<u8>,
                            pieces: &mut Vec<MkvPiece>,
                            virt_pos: &mut u64,
                            data: &[u8]| {
        if data.is_empty() {
            return;
        }
        let off = arena.len() as u32;
        arena.extend_from_slice(data);
        let len = data.len() as u32;
        *virt_pos += u64::from(len);
        // Coalesce adjacent Arena pieces so sequential header reads are 1 single slice!
        if let Some(last) = pieces.last_mut()
            && let PieceSource::Arena {
                off: prev_off,
                len: prev_len,
            } = &mut last.src
            && *prev_off + *prev_len == off
        {
            *prev_len += len;
            last.virt_end = *virt_pos;
            return;
        }
        pieces.push(MkvPiece {
            virt_end: *virt_pos,
            src: PieceSource::Arena { off, len },
        });
    };

    // Emit EBML header + Segment header placeholder (fixed 4B ID + 8B VINT size = 12 bytes)
    push_arena_slice(&mut arena, &mut pieces, &mut virt_pos, &ebml_hdr);
    let seg_size_patch_off = arena.len() + 4;
    let mut seg_hdr = Vec::with_capacity(12);
    push_ebml_id(&mut seg_hdr, ID_SEGMENT);
    push_vint_size_fixed8(&mut seg_hdr, 0);
    push_arena_slice(&mut arena, &mut pieces, &mut virt_pos, &seg_hdr);
    let seg_payload_start_virt = virt_pos;

    // Emit SeekHead placeholder (patched in-place once Cues offset is known!)
    let seek_head_patch_off = arena.len();
    push_arena_slice(&mut arena, &mut pieces, &mut virt_pos, &placeholder_seek);
    push_arena_slice(&mut arena, &mut pieces, &mut virt_pos, &info_bytes);
    push_arena_slice(&mut arena, &mut pieces, &mut virt_pos, &tracks_bytes);

    // Emit Clusters + collect CuePoints
    let mut cue_points: Vec<(u64, u64)> = Vec::with_capacity(clusters.len());
    let mut tmp_hdr = Vec::with_capacity(64);
    for (cluster_ts, range) in clusters {
        let cluster_seg_rel_pos = virt_pos - seg_payload_start_virt;
        cue_points.push((cluster_ts, cluster_seg_rel_pos));

        // Build Cluster Timestamp sub-element
        let mut ts_elem = Vec::with_capacity(12);
        push_elem_uint(&mut ts_elem, ID_TIMESTAMP, cluster_ts);

        // Compute exact Cluster body byte size
        let mut cluster_body_len = ts_elem.len() as u64;
        for b in &blocks[range.clone()] {
            let block_payload = 4 + b.payload_len(); // 1B track_vint + 2B rel_ts + 1B flags + data
            cluster_body_len += 1 + vint_size_len(block_payload) as u64 + block_payload;
        }

        tmp_hdr.clear();
        push_ebml_id(&mut tmp_hdr, ID_CLUSTER);
        push_vint_size(&mut tmp_hdr, cluster_body_len);
        tmp_hdr.extend_from_slice(&ts_elem);
        push_arena_slice(&mut arena, &mut pieces, &mut virt_pos, &tmp_hdr);

        for b in &blocks[range] {
            let payload_len = b.payload_len();
            let block_len = 4 + payload_len;
            let rel_ts = (b.pts_ms as i64 - cluster_ts as i64).clamp(i16::MIN as i64, i16::MAX as i64) as i16;
            let flags: u8 = if b.keyframe { 0x80 } else { 0x00 };

            tmp_hdr.clear();
            push_ebml_id(&mut tmp_hdr, ID_SIMPLE_BLOCK);
            push_vint_size(&mut tmp_hdr, block_len);
            tmp_hdr.push(0x80 | b.track_num); // VINT track number (1..=126)
            tmp_hdr.extend_from_slice(&rel_ts.to_be_bytes());
            tmp_hdr.push(flags);
            push_arena_slice(&mut arena, &mut pieces, &mut virt_pos, &tmp_hdr);

            for &(src_off, slen) in &b.slices {
                if b.avcc_length_prefix {
                    push_arena_slice(&mut arena, &mut pieces, &mut virt_pos, &slen.to_be_bytes());
                }
                if slen > 0 {
                    virt_pos += u64::from(slen);
                    pieces.push(MkvPiece {
                        virt_end: virt_pos,
                        src: PieceSource::Upstream {
                            track: b.upstream_idx,
                            src_off,
                            len: slen,
                        },
                    });
                }
            }
        }
    }

    // Emit Cues at end of Segment
    let cues_pos = virt_pos - seg_payload_start_virt;
    let cues_bytes = build_cues(&cue_points);
    push_arena_slice(&mut arena, &mut pieces, &mut virt_pos, &cues_bytes);

    let seg_payload_size = virt_pos - seg_payload_start_virt;

    // Patch exact Segment size (fixed 8B VINT) and final SeekHead in-place!
    let mut patched_seg_size = Vec::with_capacity(8);
    push_vint_size_fixed8(&mut patched_seg_size, seg_payload_size);
    arena[seg_size_patch_off..seg_size_patch_off + 8].copy_from_slice(&patched_seg_size);

    let final_seek = build_seek_head(&[
        (ID_INFO, info_pos),
        (ID_TRACKS, tracks_pos),
        (ID_CLUSTER, first_cluster_pos),
        (ID_CUES, cues_pos),
    ]);
    debug_assert_eq!(final_seek.len(), placeholder_seek.len());
    arena[seek_head_patch_off..seek_head_patch_off + final_seek.len()]
        .copy_from_slice(&final_seek);

    Ok(MkvIndex {
        arena: Bytes::from(arena),
        pieces: Arc::from(pieces),
        total_size: virt_pos,
    })
}

/// Parses an FPS rational string like `"30000/1001"`, `"60"`, or `"29.97"` into `(num, den)`.
pub(crate) fn parse_fps_str(raw: &str) -> Result<(u32, u32), String> {
    let s = raw.trim();
    if let Some((n_str, d_str)) = s.split_once('/') {
        let n: u32 = n_str
            .trim()
            .parse()
            .map_err(|_| format!("invalid FPS numerator in '{s}'"))?;
        let d: u32 = d_str
            .trim()
            .parse()
            .map_err(|_| format!("invalid FPS denominator in '{s}'"))?;
        if n == 0 || d == 0 {
            return Err(format!("FPS '{s}' must be non-zero"));
        }
        Ok((n, d))
    } else if let Ok(v) = s.parse::<f64>()
        && v.is_finite()
        && v > 0.0
    {
        let scaled = (v * 1000.0).round() as u32;
        if scaled == 0 {
            return Err(format!("FPS '{s}' is too small"));
        }
        Ok((scaled, 1000))
    } else {
        Err(format!("invalid FPS '{s}' (expected e.g. '30000/1001' or '60')"))
    }
}

pub(crate) fn validate_err(msg: impl Into<String>) -> VfsError {
    VfsError::new(VfsErrorKind::Io, msg.into())
}
