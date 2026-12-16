//! CRIWARE HCA -> 16-bit PCM WAV (`smpl` loop-point aware) `anymount_wasm_v1` plugin.
//!
//! Build with (default `wasmtime` JIT + SIMD128):
//! ```bash
//! RUSTFLAGS="-C target-feature=+simd128,+bulk-memory" \
//!   cargo build --release --target wasm32-unknown-unknown --manifest-path plugins/hca-wav/Cargo.toml
//! ```
//! Place `plugins/hca-wav/target/wasm32-unknown-unknown/release/anymount_plugin_hca_wav.wasm`
//! into `<home>/plugins/hca_wav.wasm` (or `<exe_dir>/plugins/hca_wav.wasm`), or reference it
//! directly with `plugin_file = "..."`.
//! For the optional `wasmi` interpreter backend (`--features wasm-wasmi`), omit `+simd128`
//! since software-emulated v128 is slower in an interpreter.

use std::cell::RefCell;
use std::io::{self, Read, Seek, SeekFrom};

use cridecoder::hca::{ClHca, HcaDecoder, HcaInfo, KeyTest};

#[link(wasm_import_module = "anymount")]
unsafe extern "C" {
    fn source_size() -> i64;
    fn source_cookie() -> i64;
    fn read_source(offset: i64, dst_ptr: i32, dst_len: i32) -> i32;
    fn sibling_size(name_ptr: i32, name_len: i32) -> i64;
    fn read_sibling(name_ptr: i32, name_len: i32, offset: i64, dst_ptr: i32, dst_len: i32) -> i32;
    fn get_param(key_ptr: i32, key_len: i32, dst_ptr: i32, dst_cap: i32) -> i32;
}

const ABI_VERSION: i32 = 1;
const DESCRIPTOR_JSON: &[u8] = br#"{"id":"hca_wav","name":"CRIWARE HCA -> WAV","description":"Decode CRIWARE HCA audio to random-access 16-bit PCM WAV with optional smpl loop points and multi-key resolution.","input_exts":[".hca"],"output_ext":".wav"}"#;

// Probe state binary layout (16 bytes):
//   [0..8]   u64 LE: resolved effective 64-bit HCA key (0 if unencrypted/keyless)
//   [8]      u8:     emit_smpl flag (0 or 1)
//   [9..12]  reserved
//   [12..16] u32 LE: header_size
const PROBE_STATE_LEN: usize = 16;

#[unsafe(no_mangle)]
pub extern "C" fn anymount_abi_version() -> i32 {
    ABI_VERSION
}

#[unsafe(no_mangle)]
pub extern "C" fn anymount_alloc(size: i32) -> i32 {
    if size <= 0 {
        return 0;
    }
    let len = size as usize;
    let mut buf = Vec::<u8>::with_capacity(len);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr as usize as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn anymount_dealloc(ptr: i32, size: i32) {
    if ptr == 0 || size <= 0 {
        return;
    }
    let len = size as usize;
    // SAFETY: Caller passes pointer and capacity originally returned by `anymount_alloc`.
    unsafe {
        let _ = Vec::from_raw_parts(ptr as usize as *mut u8, 0, len);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn anymount_describe(dst_ptr: i32, dst_cap: i32) -> i32 {
    if dst_ptr == 0 || dst_cap <= 0 {
        return DESCRIPTOR_JSON.len() as i32;
    }
    let n = DESCRIPTOR_JSON.len().min(dst_cap as usize);
    // SAFETY: Host provides a valid writable linear-memory buffer of `dst_cap` bytes.
    let dst = unsafe { std::slice::from_raw_parts_mut(dst_ptr as usize as *mut u8, n) };
    dst.copy_from_slice(&DESCRIPTOR_JSON[..n]);
    DESCRIPTOR_JSON.len() as i32
}

fn host_source_size() -> u64 {
    let sz = unsafe { source_size() };
    sz.max(0) as u64
}

fn host_source_cookie() -> u64 {
    unsafe { source_cookie() as u64 }
}

fn host_read_source_exact(offset: u64, buf: &mut [u8]) -> Result<(), i32> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = unsafe {
            read_source(
                (offset + filled as u64) as i64,
                buf.as_mut_ptr().add(filled) as usize as i32,
                (buf.len() - filled) as i32,
            )
        };
        if n <= 0 {
            return Err(if n == 0 { -2 } else { n });
        }
        filled += n as usize;
    }
    Ok(())
}

fn host_get_param(key: &str) -> Option<String> {
    let needed = unsafe { get_param(key.as_ptr() as usize as i32, key.len() as i32, 0, 0) };
    if needed < 0 {
        return None;
    }
    let len = needed as usize;
    if len == 0 {
        return Some(String::new());
    }
    let mut buf = vec![0u8; len];
    let got = unsafe {
        get_param(
            key.as_ptr() as usize as i32,
            key.len() as i32,
            buf.as_mut_ptr() as usize as i32,
            len as i32,
        )
    };
    if got < 0 {
        return None;
    }
    buf.truncate((got as usize).min(len));
    String::from_utf8(buf).ok()
}

fn host_read_sibling_all(name: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let sz = unsafe { sibling_size(name.as_ptr() as usize as i32, name.len() as i32) };
    if sz <= 0 || (sz as usize) > max_bytes {
        return None;
    }
    let total = sz as usize;
    let mut buf = vec![0u8; total];
    let mut off = 0usize;
    while off < total {
        let n = unsafe {
            read_sibling(
                name.as_ptr() as usize as i32,
                name.len() as i32,
                off as i64,
                buf.as_mut_ptr().add(off) as usize as i32,
                (total - off) as i32,
            )
        };
        if n <= 0 {
            break;
        }
        off += n as usize;
    }
    buf.truncate(off);
    Some(buf)
}

/// Minimal `Read + Seek` adapter over host `read_source` for `cridecoder::HcaDecoder::test_key`.
struct HostSourceReader {
    pos: u64,
    len: u64,
}

impl HostSourceReader {
    fn new(len: u64) -> Self {
        Self { pos: 0, len }
    }
}

impl Read for HostSourceReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let want = ((self.len - self.pos) as usize).min(buf.len());
        let n = unsafe {
            read_source(
                self.pos as i64,
                buf.as_mut_ptr() as usize as i32,
                want as i32,
            )
        };
        if n < 0 {
            return Err(io::Error::other(format!("host read_source failed ({n})")));
        }
        let n = n as usize;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for HostSourceReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next: i128 = match pos {
            SeekFrom::Start(o) => o as i128,
            SeekFrom::End(d) => self.len as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if next < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative seek"));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

fn parse_u64_key(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // Support "high:low" / "high,low" 32-bit split notation (ffmpeg / vgmstream style)
    if let Some((a, b)) = s.split_once(':').or_else(|| s.split_once(',')) {
        let hi = parse_u64_single(a)? as u32;
        let lo = parse_u64_single(b)? as u32;
        return Some(((hi as u64) << 32) | (lo as u64));
    }
    parse_u64_single(s)
}

fn parse_u64_single(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16).ok();
    }
    // If it contains hex letters a-f/A-F or is exactly 16 hex digits, parse as hex; otherwise decimal.
    if s.bytes().any(|b| b.is_ascii_alphabetic()) || (s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())) {
        u64::from_str_radix(s, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

fn combine_subkey(keycode: u64, subkey: u64) -> u64 {
    if subkey != 0 {
        keycode.wrapping_mul((subkey << 16) | (((!subkey) as u16 as u64).wrapping_add(2)))
    } else {
        keycode
    }
}

fn parse_hcakey_bytes(bytes: &[u8], out: &mut Vec<(u64, u64)>) {
    // vgmstream binary `.hcakey`: 8 bytes BE key (+ optional 2 bytes BE subkey)
    if bytes.len() == 8 && bytes.iter().any(|&b| !b.is_ascii_graphic() && !b.is_ascii_whitespace()) {
        let key = u64::from_be_bytes(bytes[..8].try_into().unwrap());
        out.push((key, 0));
        return;
    }
    if bytes.len() == 10 && bytes.iter().any(|&b| !b.is_ascii_graphic() && !b.is_ascii_whitespace()) {
        let key = u64::from_be_bytes(bytes[..8].try_into().unwrap());
        let sub = u16::from_be_bytes(bytes[8..10].try_into().unwrap()) as u64;
        out.push((key, sub));
        return;
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        for line in text.lines() {
            let trimmed = line.split('#').next().unwrap_or("").trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            if let Some(k_str) = parts.next()
                && let Some(k) = parse_u64_key(k_str)
            {
                let sub = parts.next().and_then(parse_u64_single).unwrap_or(0);
                out.push((k, sub));
            }
        }
    }
}

fn collect_key_candidates() -> Vec<(u64, u64)> {
    let mut cands: Vec<(u64, u64)> = Vec::new();
    let global_subkey = host_get_param("subkey")
        .as_deref()
        .and_then(parse_u64_single)
        .unwrap_or(0);

    // 1. Explicit `key` / `keycode` param
    if let Some(raw) = host_get_param("key").or_else(|| host_get_param("keycode"))
        && let Some(k) = parse_u64_key(&raw)
    {
        cands.push((k, global_subkey));
    }

    // 2. Sidecar `.hcakey` / `hcakey.txt` / `<stem>.hcakey` in the same VFS directory
    for sidecar in [".hcakey", "hcakey.txt"] {
        if let Some(bytes) = host_read_sibling_all(sidecar, 256 * 1024) {
            parse_hcakey_bytes(&bytes, &mut cands);
        }
    }
    if let Some(fname) = host_get_param("file_name") {
        let stem = match fname.rfind('.') {
            Some(i) if i > 0 => &fname[..i],
            _ => fname.as_str(),
        };
        let per_file = format!("{stem}.hcakey");
        if let Some(bytes) = host_read_sibling_all(&per_file, 64 * 1024) {
            parse_hcakey_bytes(&bytes, &mut cands);
        }
    }

    // 3. Candidate key pool (`keys` param merged by host from inline `keys` + `key_file`)
    if let Some(raw_pool) = host_get_param("keys") {
        parse_hcakey_bytes(raw_pool.as_bytes(), &mut cands);
    }

    // Apply global subkey fallback when candidate had subkey == 0 and global_subkey != 0
    if global_subkey != 0 {
        let mut with_sub = Vec::with_capacity(cands.len());
        for (k, s) in cands {
            with_sub.push((k, if s != 0 { s } else { global_subkey }));
        }
        cands = with_sub;
    }

    // Deduplicate preserving order
    let mut dedup = Vec::with_capacity(cands.len());
    for pair in cands {
        if !dedup.contains(&pair) {
            dedup.push(pair);
        }
    }
    dedup
}

fn resolve_hca_key(src_size: u64, info: &HcaInfo) -> u64 {
    if !info.encryption_enabled {
        return 0;
    }
    let cands = collect_key_candidates();
    if cands.is_empty() {
        return 0;
    }
    if cands.len() == 1 {
        return combine_subkey(cands[0].0, cands[0].1);
    }
    // Score candidates with `cridecoder::HcaDecoder::test_key` (vgmstream-grade multi-frame check)
    let Ok(mut dec) = HcaDecoder::from_reader(HostSourceReader::new(src_size)) else {
        return combine_subkey(cands[0].0, cands[0].1);
    };
    let mut kt = KeyTest::default();
    let mut best_effective = combine_subkey(cands[0].0, cands[0].1);
    let mut best_score = 0i32;
    for &(keycode, subkey) in &cands {
        kt.key = keycode;
        kt.subkey = subkey;
        kt.best_score = best_score;
        dec.test_key(&mut kt);
        if kt.best_score > 0 && (best_score <= 0 || kt.best_score < best_score) {
            best_score = kt.best_score;
            best_effective = combine_subkey(keycode, subkey);
            if best_score <= 10 {
                break;
            }
        }
    }
    best_effective
}

fn parse_bool_param(name: &str, default: bool) -> bool {
    match host_get_param(name) {
        Some(v) => match v.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        None => default,
    }
}

fn total_valid_samples(info: &HcaInfo) -> u64 {
    (info.block_count as u64 * info.samples_per_block as u64)
        .saturating_sub(info.encoder_delay as u64)
        .saturating_sub(info.encoder_padding as u64)
}

fn build_wav_header(info: &HcaInfo, total_pcm_bytes: u64, smpl_len: usize) -> [u8; 44] {
    let mut h = [0u8; 44];
    let riff_size = (36u64 + total_pcm_bytes + smpl_len as u64).min(u32::MAX as u64) as u32;
    let data_size = total_pcm_bytes.min(u32::MAX as u64) as u32;
    let channels = info.channel_count as u16;
    let sample_rate = info.sampling_rate;
    let block_align = channels * 2;
    let byte_rate = sample_rate.saturating_mul(block_align as u32);

    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&riff_size.to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&channels.to_le_bytes());
    h[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    h[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    h[32..34].copy_from_slice(&block_align.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes()); // 16-bit
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_size.to_le_bytes());
    h
}

fn build_smpl_chunk(info: &HcaInfo, emit_smpl: bool) -> Vec<u8> {
    if !emit_smpl || !info.loop_enabled {
        return Vec::new();
    }
    let spb = info.samples_per_block as u64;
    let delay = info.encoder_delay as u64;
    let start_sample = (info.loop_start_block as u64 * spb + info.loop_start_delay as u64)
        .saturating_sub(delay);
    let end_sample = (info.loop_end_block as u64 * spb
        + spb.saturating_sub(info.loop_end_padding as u64))
    .saturating_sub(delay)
    .saturating_sub(1);

    let sample_period_ns = if info.sampling_rate > 0 {
        (1_000_000_000u64 / info.sampling_rate as u64) as u32
    } else {
        0
    };

    let mut out = vec![0u8; 68];
    out[0..4].copy_from_slice(b"smpl");
    out[4..8].copy_from_slice(&60u32.to_le_bytes()); // chunk payload size
    out[16..20].copy_from_slice(&sample_period_ns.to_le_bytes());
    out[20..24].copy_from_slice(&60u32.to_le_bytes()); // MIDI unity note (C4)
    out[36..40].copy_from_slice(&1u32.to_le_bytes()); // num sample loops = 1
    // SampleLoop entry at offset 44 (24 bytes):
    out[44..48].copy_from_slice(&0u32.to_le_bytes()); // cue point id
    out[48..52].copy_from_slice(&0u32.to_le_bytes()); // type = forward loop
    out[52..56].copy_from_slice(&(start_sample.min(u32::MAX as u64) as u32).to_le_bytes());
    out[56..60].copy_from_slice(&(end_sample.min(u32::MAX as u64) as u32).to_le_bytes());
    out[60..64].copy_from_slice(&0u32.to_le_bytes()); // fraction
    out[64..68].copy_from_slice(&0u32.to_le_bytes()); // play count = 0 (infinite)
    out
}

#[unsafe(no_mangle)]
pub extern "C" fn anymount_probe(out_meta_ptr: i32, out_meta_cap: i32) -> i64 {
    let src_size = host_source_size();
    if src_size < 16 {
        return -1;
    }
    let mut hdr8 = [0u8; 8];
    if host_read_source_exact(0, &mut hdr8).is_err() {
        return -1;
    }
    let Some(header_size) = ClHca::is_hca_file(&hdr8) else {
        return -1;
    };
    if !(10..=0x4000).contains(&header_size) || (header_size as u64) > src_size {
        return -1;
    }
    let mut full_hdr = vec![0u8; header_size];
    if host_read_source_exact(0, &mut full_hdr).is_err() {
        return -1;
    }

    let mut hca = Box::new(ClHca::new());
    if hca.decode_header(&full_hdr).is_err() {
        return -1;
    }
    let Ok(info) = hca.get_info() else {
        return -1;
    };
    let encoded_end = info.header_size as u64 + info.block_count as u64 * info.block_size as u64;
    if src_size < encoded_end || info.channel_count == 0 || info.block_size == 0 {
        return -1;
    }

    let emit_smpl = parse_bool_param("emit_smpl", true);
    let smpl_len = if emit_smpl && info.loop_enabled { 68 } else { 0 };
    let total_samples = total_valid_samples(&info);
    let Some(total_pcm_bytes) = total_samples.checked_mul(info.channel_count as u64 * 2) else {
        return -1;
    };
    let Some(wav_len) = total_pcm_bytes.checked_add(44 + smpl_len as u64) else {
        return -1;
    };

    let effective_key = resolve_hca_key(src_size, &info);

    if out_meta_ptr != 0 && (out_meta_cap as usize) >= 4 + PROBE_STATE_LEN {
        let mut state = [0u8; 4 + PROBE_STATE_LEN];
        state[0..4].copy_from_slice(&(PROBE_STATE_LEN as u32).to_le_bytes());
        state[4..12].copy_from_slice(&effective_key.to_le_bytes());
        state[12] = u8::from(emit_smpl);
        state[16..20].copy_from_slice(&(header_size as u32).to_le_bytes());
        // SAFETY: Host provided a valid writable buffer of at least `4 + PROBE_STATE_LEN` bytes.
        let dst = unsafe {
            std::slice::from_raw_parts_mut(out_meta_ptr as usize as *mut u8, 4 + PROBE_STATE_LEN)
        };
        dst.copy_from_slice(&state);
    }

    wav_len as i64
}

struct CachedDecoder {
    cookie: u64,
    effective_key: u64,
    emit_smpl: bool,
    info: HcaInfo,
    hca: Box<ClHca>,
    wav_header: [u8; 44],
    smpl_chunk: Vec<u8>,
    total_pcm_bytes: u64,
    total_wav_bytes: u64,
    next_block: u32,
    /// Block index whose decoded PCM currently sits in `pcm_buf` (avoids resetting & re-decoding
    /// the boundary block across consecutive unaligned sequential read chunks).
    pcm_block: Option<u32>,
    pcm_buf: Vec<i16>,
    raw_buf: Vec<u8>,
}

impl CachedDecoder {
    fn init(cookie: u64, effective_key: u64, emit_smpl: bool, header_size: usize) -> Result<Self, i32> {
        let mut full_hdr = vec![0u8; header_size];
        host_read_source_exact(0, &mut full_hdr)?;
        let mut hca = Box::new(ClHca::new());
        hca.decode_header(&full_hdr).map_err(|_| -3)?;
        if effective_key != 0 {
            hca.set_key(effective_key);
        }
        let info = hca.get_info().map_err(|_| -3)?;
        let total_samples = total_valid_samples(&info);
        let total_pcm_bytes = total_samples * info.channel_count as u64 * 2;
        let smpl_chunk = build_smpl_chunk(&info, emit_smpl);
        let wav_header = build_wav_header(&info, total_pcm_bytes, smpl_chunk.len());
        let total_wav_bytes = 44 + total_pcm_bytes + smpl_chunk.len() as u64;
        let pcm_buf = vec![0i16; info.channel_count as usize * info.samples_per_block];
        Ok(Self {
            cookie,
            effective_key,
            emit_smpl,
            info,
            hca,
            wav_header,
            smpl_chunk,
            total_pcm_bytes,
            total_wav_bytes,
            next_block: u32::MAX,
            pcm_block: None,
            pcm_buf,
            raw_buf: Vec::new(),
        })
    }

    fn emit_block_pcm(
        &self,
        b: u32,
        offset: u64,
        pcm_req_start: u64,
        pcm_req_end: u64,
        dst: &mut [u8],
    ) {
        let channels = self.info.channel_count as usize;
        let bytes_per_sample_frame = (channels * 2) as u64;
        let spb = self.info.samples_per_block as u64;
        let delay = self.info.encoder_delay as u64;
        let block_raw_start = b as u64 * spb;
        let block_raw_end = block_raw_start + spb;

        let valid_raw_start = block_raw_start.max(delay);
        let valid_raw_end =
            block_raw_end.min(delay + self.total_pcm_bytes / bytes_per_sample_frame);
        if valid_raw_start >= valid_raw_end {
            return;
        }
        let valid_byte_start = (valid_raw_start - delay) * bytes_per_sample_frame;
        let valid_byte_end = (valid_raw_end - delay) * bytes_per_sample_frame;
        let copy_byte_start = valid_byte_start.max(pcm_req_start);
        let copy_byte_end = valid_byte_end.min(pcm_req_end);
        if copy_byte_start >= copy_byte_end {
            return;
        }
        // WASM32 is strictly little-endian, so `&[i16]` is already wire-format 16-bit LE PCM.
        // SAFETY: `self.pcm_buf` is a valid initialized `[i16]` slice of `len * 2` bytes.
        let pcm_bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                self.pcm_buf.as_ptr().cast::<u8>(),
                self.pcm_buf.len() * 2,
            )
        };
        let src_start = ((copy_byte_start + delay * bytes_per_sample_frame)
            - block_raw_start * bytes_per_sample_frame) as usize;
        let copy_len = (copy_byte_end - copy_byte_start) as usize;
        let dst_start = (44 + copy_byte_start - offset) as usize;
        dst[dst_start..dst_start + copy_len]
            .copy_from_slice(&pcm_bytes[src_start..src_start + copy_len]);
    }

    fn read_range(&mut self, offset: u64, dst: &mut [u8]) -> Result<usize, i32> {
        if dst.is_empty() || offset >= self.total_wav_bytes {
            return Ok(0);
        }
        let end = offset.saturating_add(dst.len() as u64).min(self.total_wav_bytes);
        let total_out = (end - offset) as usize;
        let mut written = 0usize;

        // 1. WAV Header region [0 .. 44)
        if offset < 44 {
            let h_start = offset as usize;
            let h_end = (end.min(44)) as usize;
            let n = h_end - h_start;
            dst[written..written + n].copy_from_slice(&self.wav_header[h_start..h_end]);
            written += n;
        }

        // 2. PCM Data region [44 .. 44 + total_pcm_bytes)
        let pcm_end_abs = 44 + self.total_pcm_bytes;
        let cur_abs = offset + written as u64;
        if cur_abs < pcm_end_abs && written < total_out {
            let pcm_req_start = cur_abs - 44;
            let pcm_req_end = end.min(pcm_end_abs) - 44;
            let channels = self.info.channel_count as usize;
            let bytes_per_sample_frame = (channels * 2) as u64;
            let spb = self.info.samples_per_block as u64;
            let delay = self.info.encoder_delay as u64;
            let block_size = self.info.block_size as usize;

            let first_trimmed_sample = pcm_req_start / bytes_per_sample_frame;
            let last_trimmed_sample = (pcm_req_end - 1) / bytes_per_sample_frame;

            let first_block = ((first_trimmed_sample + delay) / spb) as u32;
            let last_block = (((last_trimmed_sample + delay) / spb) as u32)
                .min(self.info.block_count.saturating_sub(1));

            // If `first_block` is already decoded in `self.pcm_buf`, emit its remaining tail
            // without resetting the live IMDCT state or re-reading the boundary block!
            let decode_first = if self.pcm_block == Some(first_block) {
                self.emit_block_pcm(first_block, offset, pcm_req_start, pcm_req_end, dst);
                first_block.saturating_add(1)
            } else {
                first_block
            };

            if decode_first <= last_block {
                // Decide if we can reuse sequential live IMDCT state or need 1-block preroll
                let fetch_start_block = if self.next_block == decode_first {
                    decode_first
                } else {
                    self.hca.decode_reset();
                    self.pcm_block = None;
                    let preroll = decode_first.saturating_sub(1);
                    self.next_block = preroll;
                    preroll
                };

                let num_fetch_blocks = (last_block - fetch_start_block + 1) as usize;
                let fetch_bytes = num_fetch_blocks * block_size;
                self.raw_buf.resize(fetch_bytes, 0);
                let raw_offset =
                    self.info.header_size as u64 + fetch_start_block as u64 * block_size as u64;
                host_read_source_exact(raw_offset, &mut self.raw_buf)?;

                for b in fetch_start_block..=last_block {
                    let rel = (b - fetch_start_block) as usize;
                    let block_slice = &mut self.raw_buf[rel * block_size..(rel + 1) * block_size];
                    self.hca.decode_block(block_slice).map_err(|_| -4)?;
                    self.next_block = b + 1;

                    if b < decode_first {
                        // Preroll block only primes IMDCT overlap state
                        continue;
                    }

                    self.hca.read_samples_16(&mut self.pcm_buf);
                    self.pcm_block = Some(b);
                    self.emit_block_pcm(b, offset, pcm_req_start, pcm_req_end, dst);
                }
            }
            written += (pcm_req_end - pcm_req_start) as usize;
        }

        // 3. Optional WAV `smpl` loop chunk [44 + total_pcm_bytes .. total_wav_bytes)
        let cur_abs = offset + written as u64;
        if cur_abs >= pcm_end_abs && written < total_out && !self.smpl_chunk.is_empty() {
            let s_start = (cur_abs - pcm_end_abs) as usize;
            let s_end = (end - pcm_end_abs) as usize;
            let n = s_end.saturating_sub(s_start).min(total_out - written);
            dst[written..written + n].copy_from_slice(&self.smpl_chunk[s_start..s_start + n]);
            written += n;
        }

        Ok(written)
    }
}

thread_local! {
    static CACHED_DECODER: RefCell<Option<CachedDecoder>> = const { RefCell::new(None) };
}

#[unsafe(no_mangle)]
pub extern "C" fn anymount_read_range(
    offset: i64,
    dst_ptr: i32,
    dst_len: i32,
    state_ptr: i32,
    state_len: i32,
) -> i32 {
    if offset < 0 || dst_ptr == 0 || dst_len <= 0 {
        return 0;
    }
    if state_ptr == 0 || (state_len as usize) < PROBE_STATE_LEN {
        return -2;
    }
    // SAFETY: Host passes valid probe_state buffer of length `state_len`.
    let state = unsafe { std::slice::from_raw_parts(state_ptr as usize as *const u8, state_len as usize) };
    let effective_key = u64::from_le_bytes(state[0..8].try_into().unwrap());
    let emit_smpl = state[8] != 0;
    let header_size = u32::from_le_bytes(state[12..16].try_into().unwrap()) as usize;
    let cookie = host_source_cookie();

    // SAFETY: Host provides valid writable output slice of length `dst_len`.
    let dst = unsafe { std::slice::from_raw_parts_mut(dst_ptr as usize as *mut u8, dst_len as usize) };

    CACHED_DECODER.with(|cell| {
        let mut guard = cell.borrow_mut();
        let need_init = match guard.as_ref() {
            Some(c) => {
                c.cookie != cookie
                    || c.effective_key != effective_key
                    || c.emit_smpl != emit_smpl
            }
            None => true,
        };
        if need_init {
            match CachedDecoder::init(cookie, effective_key, emit_smpl, header_size) {
                Ok(dec) => *guard = Some(dec),
                Err(code) => return code,
            }
        }
        match guard.as_mut().unwrap().read_range(offset as u64, dst) {
            Ok(n) => n as i32,
            Err(code) => code,
        }
    })
}
