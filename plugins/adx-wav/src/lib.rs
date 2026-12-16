//! CRIWARE ADX -> 16-bit PCM WAV (`smpl` loop-point aware) `anymount_wasm_v1` plugin.
//!
//! Pure zero-dependency Rust implementation:
//! - Self-describing `"anymount.descriptor"` WASM Custom Section (zero-JIT discovery + UI params);
//! - Zero-blocking `anymount_probe()` validating `0x80 0x00` + `(c)CRI` copyright signature;
//! - Exact 2nd-order CRI ADX IIR ADPCM decoder with 32-block warmup on mid-file seeks;
//! - Optional Type 8 / Type 9 LCG keystream decryption with O(log N) affine jump for instant seeks;
//! - Standard 68-byte WAV `smpl` loop chunk emission for seamless looping.

use std::cell::RefCell;

#[link(wasm_import_module = "anymount")]
unsafe extern "C" {
    fn source_size() -> i64;
    fn source_cookie() -> i64;
    fn read_source(offset: i64, dst_ptr: i32, dst_len: i32) -> i32;
    fn get_param(key_ptr: i32, key_len: i32, dst_ptr: i32, dst_cap: i32) -> i32;
}

const ABI_VERSION: i32 = 1;
const WARMUP_FRAMES: u32 = 32;

const DESCRIPTOR_BYTES: &[u8] = br#"{"abi_version":1,"id":"adx_wav","name":"CRIWARE ADX -> WAV","description":"Decode CRIWARE ADX audio to random-access 16-bit PCM WAV with smpl loop points and optional Type 8/9 decryption.","input_exts":[".adx"],"output_ext":".wav","params":[{"key":"emit_smpl","label":"Embed WAV smpl loop","kind":"boolean","default":true,"description":"Append a standard WAV smpl chunk when the ADX track contains loop points."},{"key":"key","label":"ADX decryption key","kind":"string","secret":true,"placeholder":"start,mult,add or 0x...","description":"Optional Type 8/9 ADX XOR key (leave empty for unencrypted .adx files)."}]}"#;

#[used]
#[unsafe(link_section = "anymount.descriptor")]
static ANYMOUNT_DESCRIPTOR: [u8; DESCRIPTOR_BYTES.len()] = {
    let mut arr = [0u8; DESCRIPTOR_BYTES.len()];
    let mut i = 0;
    while i < DESCRIPTOR_BYTES.len() {
        arr[i] = DESCRIPTOR_BYTES[i];
        i += 1;
    }
    arr
};

// Probe state binary layout (40 bytes):
//   [0..4]   u32 LE: data_offset
//   [4..8]   u32 LE: sample_rate
//   [8..12]  u32 LE: total_samples
//   [12..16] u32 LE: loop_start_sample
//   [16..20] u32 LE: loop_end_sample
//   [20..22] u16 LE: highpass_freq
//   [22]     u8:     channels
//   [23]     u8:     block_size
//   [24]     u8:     encoding_type
//   [25]     u8:     flags (0, 8, 9)
//   [26]     u8:     loop_enabled (0 or 1)
//   [27]     u8:     emit_smpl (0 or 1)
//   [28..40] reserved
const PROBE_STATE_LEN: usize = 40;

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
    unsafe {
        let _ = Vec::from_raw_parts(ptr as usize as *mut u8, 0, len);
    }
}

fn host_source_size() -> u64 {
    unsafe { source_size() }.max(0) as u64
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

fn parse_bool_param(key: &str, default: bool) -> bool {
    match host_get_param(key).as_deref().map(str::trim) {
        Some("1" | "true" | "TRUE" | "yes" | "on") => true,
        Some("0" | "false" | "FALSE" | "no" | "off") => false,
        _ => default,
    }
}

#[derive(Clone, Copy)]
struct AdxHeader {
    data_offset: u32,
    sample_rate: u32,
    total_samples: u32,
    loop_start_sample: u32,
    loop_end_sample: u32,
    highpass_freq: u16,
    channels: u8,
    block_size: u8,
    encoding_type: u8,
    flags: u8,
    loop_enabled: bool,
    emit_smpl: bool,
}

impl AdxHeader {
    fn samples_per_block(&self) -> u32 {
        (u32::from(self.block_size) - 2) * 2
    }

    fn frame_bytes(&self) -> usize {
        usize::from(self.block_size) * usize::from(self.channels)
    }

    fn smpl_len(&self) -> usize {
        if self.emit_smpl && self.loop_enabled && self.loop_end_sample > self.loop_start_sample {
            68
        } else {
            0
        }
    }

    fn total_pcm_bytes(&self) -> Option<u64> {
        u64::from(self.total_samples).checked_mul(u64::from(self.channels) * 2)
    }

    fn encode_state(&self) -> [u8; PROBE_STATE_LEN] {
        let mut s = [0u8; PROBE_STATE_LEN];
        s[0..4].copy_from_slice(&self.data_offset.to_le_bytes());
        s[4..8].copy_from_slice(&self.sample_rate.to_le_bytes());
        s[8..12].copy_from_slice(&self.total_samples.to_le_bytes());
        s[12..16].copy_from_slice(&self.loop_start_sample.to_le_bytes());
        s[16..20].copy_from_slice(&self.loop_end_sample.to_le_bytes());
        s[20..22].copy_from_slice(&self.highpass_freq.to_le_bytes());
        s[22] = self.channels;
        s[23] = self.block_size;
        s[24] = self.encoding_type;
        s[25] = self.flags;
        s[26] = u8::from(self.loop_enabled);
        s[27] = u8::from(self.emit_smpl);
        s
    }

    fn decode_state(s: &[u8]) -> Option<Self> {
        if s.len() < PROBE_STATE_LEN {
            return None;
        }
        let channels = s[22];
        let block_size = s[23];
        if channels == 0 || channels > 8 || block_size < 3 {
            return None;
        }
        Some(Self {
            data_offset: u32::from_le_bytes([s[0], s[1], s[2], s[3]]),
            sample_rate: u32::from_le_bytes([s[4], s[5], s[6], s[7]]),
            total_samples: u32::from_le_bytes([s[8], s[9], s[10], s[11]]),
            loop_start_sample: u32::from_le_bytes([s[12], s[13], s[14], s[15]]),
            loop_end_sample: u32::from_le_bytes([s[16], s[17], s[18], s[19]]),
            highpass_freq: u16::from_le_bytes([s[20], s[21]]),
            channels,
            block_size,
            encoding_type: s[24],
            flags: s[25],
            loop_enabled: s[26] != 0,
            emit_smpl: s[27] != 0,
        })
    }
}

fn parse_adx_header(src_size: u64) -> Option<AdxHeader> {
    if src_size < 24 {
        return None;
    }
    let mut head20 = [0u8; 20];
    host_read_source_exact(0, &mut head20).ok()?;
    if head20[0] != 0x80 || head20[1] != 0x00 {
        return None;
    }
    let copyright_off = u16::from_be_bytes([head20[2], head20[3]]) as usize;
    if !(20..=4096).contains(&copyright_off) {
        return None;
    }
    let data_offset = copyright_off + 4;
    if (data_offset as u64) > src_size {
        return None;
    }

    let encoding_type = head20[4];
    let block_size = head20[5];
    let sample_bitdepth = head20[6];
    let channels = head20[7];
    let sample_rate = u32::from_be_bytes([head20[8], head20[9], head20[10], head20[11]]);
    let total_samples = u32::from_be_bytes([head20[12], head20[13], head20[14], head20[15]]);
    let highpass_freq = u16::from_be_bytes([head20[16], head20[17]]);
    let version = head20[18];
    let flags = head20[19];

    if encoding_type != 3 || sample_bitdepth != 4 || !(3..=64).contains(&block_size) {
        return None;
    }
    if channels == 0 || channels > 8 || sample_rate == 0 {
        return None;
    }

    let mut full_hdr = vec![0u8; data_offset];
    host_read_source_exact(0, &mut full_hdr).ok()?;
    if &full_hdr[copyright_off - 2..copyright_off + 4] != b"(c)CRI" {
        return None;
    }

    // Parse optional loop block (v3 starts at 0x18, v4 starts at 0x24)
    let (loop_enabled, loop_start_sample, loop_end_sample) = if version == 3 && copyright_off >= 0x2E {
        let en = u32::from_be_bytes([full_hdr[0x18], full_hdr[0x19], full_hdr[0x1A], full_hdr[0x1B]]);
        let start = u32::from_be_bytes([full_hdr[0x1C], full_hdr[0x1D], full_hdr[0x1E], full_hdr[0x1F]]);
        let end = u32::from_be_bytes([full_hdr[0x24], full_hdr[0x25], full_hdr[0x26], full_hdr[0x27]]);
        (en != 0 && end > start, start, end)
    } else if version == 4 && copyright_off >= 0x3A {
        let en = u32::from_be_bytes([full_hdr[0x24], full_hdr[0x25], full_hdr[0x26], full_hdr[0x27]]);
        let start = u32::from_be_bytes([full_hdr[0x28], full_hdr[0x29], full_hdr[0x2A], full_hdr[0x2B]]);
        let end = u32::from_be_bytes([full_hdr[0x30], full_hdr[0x31], full_hdr[0x32], full_hdr[0x33]]);
        (en != 0 && end > start, start, end)
    } else {
        (false, 0, 0)
    };

    let spb = (u32::from(block_size) - 2) * 2;
    let total_frames = total_samples.div_ceil(spb);
    let min_bytes = (data_offset as u64)
        + u64::from(total_frames) * u64::from(block_size) * u64::from(channels);
    // Allow trailing ADX EOF footer (0x8001) or slight truncation gracefully by clamping total_samples
    let clamped_samples = if src_size < min_bytes {
        let avail_frames =
            src_size.saturating_sub(data_offset as u64) / (u64::from(block_size) * u64::from(channels));
        (avail_frames * u64::from(spb)).min(u64::from(total_samples)) as u32
    } else {
        total_samples
    };

    Some(AdxHeader {
        data_offset: data_offset as u32,
        sample_rate,
        total_samples: clamped_samples,
        loop_start_sample,
        loop_end_sample: loop_end_sample.min(clamped_samples),
        highpass_freq,
        channels,
        block_size,
        encoding_type,
        flags,
        loop_enabled,
        emit_smpl: parse_bool_param("emit_smpl", true),
    })
}

#[derive(Clone, Copy)]
struct AdxXorLcg {
    start: u32,
    mult: u32,
    add: u32,
    mask: u16,
}

impl AdxXorLcg {
    fn from_param(flags: u8, raw: &str) -> Option<Self> {
        if flags != 8 && flags != 9 {
            return None;
        }
        let s = raw.trim();
        if s.is_empty() {
            return None;
        }
        let mask = if flags == 9 { 0x1FFF } else { 0x7FFF };
        // Format 1: "start,mult,add" (hex or decimal)
        let parts: Vec<&str> = s.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
        if parts.len() == 3 {
            let start = parse_u16_any(parts[0])? as u32;
            let mult = parse_u16_any(parts[1])? as u32;
            let add = parse_u16_any(parts[2])? as u32;
            return Some(Self {
                start: start & 0x7FFF,
                mult: mult & 0x7FFF,
                add: add & 0x7FFF,
                mask,
            });
        }
        // Format 2: 48-bit packed hex "0xSSSSMMMMAAAA"
        if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))
            && let Ok(v) = u64::from_str_radix(hex, 16)
        {
            return Some(Self {
                start: ((v >> 32) & 0x7FFF) as u32,
                mult: ((v >> 16) & 0x7FFF) as u32,
                add: (v & 0x7FFF) as u32,
                mask,
            });
        }
        None
    }

    /// Computes the LCG state after `steps` transitions in O(log steps) modulo 32768.
    fn state_at(&self, mut steps: u64) -> u32 {
        let mut a = self.mult & 0x7FFF;
        let mut b = self.add & 0x7FFF;
        let mut acc_a = 1u32;
        let mut acc_b = 0u32;
        while steps > 0 {
            if (steps & 1) != 0 {
                acc_a = (acc_a * a) & 0x7FFF;
                acc_b = (acc_b * a + b) & 0x7FFF;
            }
            b = (b * a + b) & 0x7FFF;
            a = (a * a) & 0x7FFF;
            steps >>= 1;
        }
        (acc_a * (self.start & 0x7FFF) + acc_b) & 0x7FFF
    }

    #[inline]
    fn next(&self, state: &mut u32) -> u16 {
        let cur = (*state as u16) & self.mask;
        *state = (*state * self.mult + self.add) & 0x7FFF;
        cur
    }
}

fn parse_u16_any(s: &str) -> Option<u16> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u16::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u16>().ok()
    }
}

fn calc_adx_coeffs(highpass_freq: u16, sample_rate: u32) -> (i32, i32) {
    if highpass_freq == 0 || sample_rate == 0 {
        return (0, 0);
    }
    let z = (2.0 * std::f64::consts::PI * f64::from(highpass_freq) / f64::from(sample_rate)).cos();
    let a = std::f64::consts::SQRT_2 - z;
    let b = std::f64::consts::SQRT_2 - 1.0;
    let disc = ((a + b) * (a - b)).max(0.0);
    let c = (a - disc.sqrt()) / b;
    let coef1 = (c * 8192.0).round() as i32;
    let coef2 = -(c * c * 4096.0).round() as i32;
    (coef1, coef2)
}

fn build_wav_header(hdr: &AdxHeader, total_pcm_bytes: u64, smpl_len: usize) -> [u8; 44] {
    let mut h = [0u8; 44];
    let riff_size = (36u64 + total_pcm_bytes + smpl_len as u64).min(u32::MAX as u64) as u32;
    let data_size = total_pcm_bytes.min(u32::MAX as u64) as u32;
    let channels = u16::from(hdr.channels);
    let block_align = channels * 2;
    let byte_rate = hdr.sample_rate.saturating_mul(u32::from(block_align));

    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&riff_size.to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&channels.to_le_bytes());
    h[24..28].copy_from_slice(&hdr.sample_rate.to_le_bytes());
    h[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    h[32..34].copy_from_slice(&block_align.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_size.to_le_bytes());
    h
}

fn build_smpl_chunk(hdr: &AdxHeader) -> Vec<u8> {
    if hdr.smpl_len() == 0 {
        return Vec::new();
    }
    let sample_period_ns = if hdr.sample_rate > 0 {
        (1_000_000_000u64 / u64::from(hdr.sample_rate)) as u32
    } else {
        0
    };
    let end_inclusive = hdr.loop_end_sample.saturating_sub(1);
    let mut out = vec![0u8; 68];
    out[0..4].copy_from_slice(b"smpl");
    out[4..8].copy_from_slice(&60u32.to_le_bytes());
    out[16..20].copy_from_slice(&sample_period_ns.to_le_bytes());
    out[20..24].copy_from_slice(&60u32.to_le_bytes());
    out[36..40].copy_from_slice(&1u32.to_le_bytes());
    out[52..56].copy_from_slice(&hdr.loop_start_sample.to_le_bytes());
    out[56..60].copy_from_slice(&end_inclusive.to_le_bytes());
    out
}

#[unsafe(no_mangle)]
pub extern "C" fn anymount_probe(out_meta_ptr: i32, out_meta_cap: i32) -> i64 {
    let src_size = host_source_size();
    let Some(hdr) = parse_adx_header(src_size) else {
        return -1;
    };
    let Some(total_pcm_bytes) = hdr.total_pcm_bytes() else {
        return -1;
    };
    let smpl_len = hdr.smpl_len();
    let Some(wav_len) = total_pcm_bytes.checked_add(44 + smpl_len as u64) else {
        return -1;
    };

    if out_meta_ptr != 0 && (out_meta_cap as usize) >= 4 + PROBE_STATE_LEN {
        let mut state = [0u8; 4 + PROBE_STATE_LEN];
        state[0..4].copy_from_slice(&(PROBE_STATE_LEN as u32).to_le_bytes());
        state[4..4 + PROBE_STATE_LEN].copy_from_slice(&hdr.encode_state());
        let dst = unsafe {
            std::slice::from_raw_parts_mut(out_meta_ptr as usize as *mut u8, 4 + PROBE_STATE_LEN)
        };
        dst.copy_from_slice(&state);
    }

    wav_len as i64
}

struct CachedAdxDecoder {
    cookie: u64,
    hdr: AdxHeader,
    coef1: i32,
    coef2: i32,
    lcg: Option<AdxXorLcg>,
    lcg_state: u32,
    wav_header: [u8; 44],
    smpl_chunk: Vec<u8>,
    total_pcm_bytes: u64,
    total_wav_bytes: u64,
    hist: [[i32; 2]; 8],
    next_frame: u32,
    pcm_frame: Option<u32>,
    pcm_buf: Vec<i16>,
    raw_buf: Vec<u8>,
}

impl CachedAdxDecoder {
    fn new(cookie: u64, hdr: AdxHeader) -> Self {
        let (coef1, coef2) = calc_adx_coeffs(hdr.highpass_freq, hdr.sample_rate);
        let key_str = host_get_param("key").unwrap_or_default();
        let lcg = AdxXorLcg::from_param(hdr.flags, &key_str);
        let lcg_state = lcg.map(|l| l.start).unwrap_or(0);
        let total_pcm_bytes = hdr.total_pcm_bytes().unwrap_or(0);
        let smpl_chunk = build_smpl_chunk(&hdr);
        let wav_header = build_wav_header(&hdr, total_pcm_bytes, smpl_chunk.len());
        let total_wav_bytes = 44 + total_pcm_bytes + smpl_chunk.len() as u64;
        let spb = hdr.samples_per_block() as usize;
        let ch = usize::from(hdr.channels);
        Self {
            cookie,
            hdr,
            coef1,
            coef2,
            lcg,
            lcg_state,
            wav_header,
            smpl_chunk,
            total_pcm_bytes,
            total_wav_bytes,
            hist: [[0; 2]; 8],
            next_frame: 0,
            pcm_frame: None,
            pcm_buf: vec![0i16; spb * ch],
            raw_buf: vec![0u8; hdr.frame_bytes()],
        }
    }

    fn decode_one_frame(&mut self, frame_idx: u32) -> Result<(), i32> {
        let fb = self.hdr.frame_bytes();
        let src_off = u64::from(self.hdr.data_offset) + u64::from(frame_idx) * fb as u64;
        host_read_source_exact(src_off, &mut self.raw_buf)?;

        let ch_count = usize::from(self.hdr.channels);
        let bsz = usize::from(self.hdr.block_size);
        let spb = self.hdr.samples_per_block() as usize;

        for ch in 0..ch_count {
            let blk = &self.raw_buf[ch * bsz..(ch + 1) * bsz];
            let mut raw_scale = u16::from_be_bytes([blk[0], blk[1]]);
            if let Some(lcg) = self.lcg {
                raw_scale ^= lcg.next(&mut self.lcg_state);
            }
            let scale = i32::from(raw_scale & 0x1FFF);
            let mut s1 = self.hist[ch][0];
            let mut s2 = self.hist[ch][1];

            let mut sample_idx = 0usize;
            for &byte in &blk[2..bsz] {
                let hi = (byte as i8 >> 4) as i32;
                let lo = (((byte << 4) as i8) >> 4) as i32;
                for nib in [hi, lo] {
                    let pred = (self.coef1 * s1 + self.coef2 * s2) >> 12;
                    let s = (nib * scale + pred).clamp(-32768, 32767);
                    s2 = s1;
                    s1 = s;
                    if sample_idx < spb {
                        self.pcm_buf[sample_idx * ch_count + ch] = s as i16;
                        sample_idx += 1;
                    }
                }
            }
            self.hist[ch][0] = s1;
            self.hist[ch][1] = s2;
        }
        self.next_frame = frame_idx + 1;
        self.pcm_frame = Some(frame_idx);
        Ok(())
    }

    fn ensure_frame(&mut self, target_frame: u32) -> Result<(), i32> {
        if self.pcm_frame == Some(target_frame) {
            return Ok(());
        }
        if target_frame < self.next_frame || target_frame > self.next_frame + WARMUP_FRAMES * 2 {
            // Reset IIR history and jump to `target_frame - WARMUP_FRAMES`
            let start = target_frame.saturating_sub(WARMUP_FRAMES);
            self.hist = [[0; 2]; 8];
            if let Some(lcg) = self.lcg {
                let steps = u64::from(start) * u64::from(self.hdr.channels);
                self.lcg_state = lcg.state_at(steps);
            }
            self.next_frame = start;
            self.pcm_frame = None;
        }
        while self.next_frame <= target_frame {
            self.decode_one_frame(self.next_frame)?;
        }
        Ok(())
    }

    fn read_range(&mut self, offset: u64, out: &mut [u8]) -> Result<usize, i32> {
        if offset >= self.total_wav_bytes || out.is_empty() {
            return Ok(0);
        }
        let max_len = (self.total_wav_bytes - offset).min(out.len() as u64) as usize;
        let mut written = 0usize;
        let mut cur = offset;

        // 1. 44-byte WAV header
        if cur < 44 && written < max_len {
            let start = cur as usize;
            let take = (44 - start).min(max_len - written);
            out[written..written + take].copy_from_slice(&self.wav_header[start..start + take]);
            written += take;
            cur += take as u64;
        }

        // 2. Interleaved 16-bit PCM data
        let pcm_end = 44 + self.total_pcm_bytes;
        if cur >= 44 && cur < pcm_end && written < max_len {
            let bytes_per_sample_frame = u64::from(self.hdr.channels) * 2;
            let spb = u64::from(self.hdr.samples_per_block());
            let bytes_per_adx_frame = spb * bytes_per_sample_frame;

            while cur < pcm_end && written < max_len {
                let pcm_off = cur - 44;
                let frame_idx = (pcm_off / bytes_per_adx_frame) as u32;
                let in_frame = (pcm_off % bytes_per_adx_frame) as usize;
                self.ensure_frame(frame_idx)?;

                let avail_in_frame = (bytes_per_adx_frame as usize)
                    .saturating_sub(in_frame)
                    .min((pcm_end - cur) as usize);
                let take = avail_in_frame.min(max_len - written);

                let mut copied = 0usize;
                let mut byte_pos = in_frame;
                while copied < take {
                    let s = self.pcm_buf[byte_pos >> 1].to_le_bytes();
                    if (byte_pos & 1) == 0 && copied + 2 <= take {
                        out[written + copied] = s[0];
                        out[written + copied + 1] = s[1];
                        copied += 2;
                        byte_pos += 2;
                    } else {
                        out[written + copied] = s[byte_pos & 1];
                        copied += 1;
                        byte_pos += 1;
                    }
                }
                written += take;
                cur += take as u64;
            }
        }

        // 3. Optional trailing 68-byte WAV `smpl` loop chunk
        if cur >= pcm_end && written < max_len && !self.smpl_chunk.is_empty() {
            let start = (cur - pcm_end) as usize;
            if start < self.smpl_chunk.len() {
                let take = (self.smpl_chunk.len() - start).min(max_len - written);
                out[written..written + take].copy_from_slice(&self.smpl_chunk[start..start + take]);
                written += take;
            }
        }

        Ok(written)
    }
}

thread_local! {
    static DECODER_CACHE: RefCell<Option<CachedAdxDecoder>> = const { RefCell::new(None) };
}

#[unsafe(no_mangle)]
pub extern "C" fn anymount_read_range(
    offset: i64,
    out_ptr: i32,
    out_len: i32,
    meta_ptr: i32,
    meta_len: i32,
) -> i32 {
    if offset < 0 || out_ptr == 0 || out_len < 0 {
        return -1;
    }
    if out_len == 0 {
        return 0;
    }
    let cookie = host_source_cookie();
    let hdr = if meta_ptr != 0 && meta_len >= PROBE_STATE_LEN as i32 {
        let meta_slice =
            unsafe { std::slice::from_raw_parts(meta_ptr as usize as *const u8, meta_len as usize) };
        match AdxHeader::decode_state(meta_slice) {
            Some(h) => h,
            None => return -1,
        }
    } else {
        match parse_adx_header(host_source_size()) {
            Some(h) => h,
            None => return -1,
        }
    };

    let out_buf =
        unsafe { std::slice::from_raw_parts_mut(out_ptr as usize as *mut u8, out_len as usize) };

    DECODER_CACHE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let needs_reinit = match slot.as_ref() {
            Some(dec) => {
                dec.cookie != cookie
                    || dec.hdr.emit_smpl != hdr.emit_smpl
                    || dec.hdr.data_offset != hdr.data_offset
            }
            None => true,
        };
        if needs_reinit {
            *slot = Some(CachedAdxDecoder::new(cookie, hdr));
        }
        match slot.as_mut().unwrap().read_range(offset as u64, out_buf) {
            Ok(n) => n as i32,
            Err(code) => code,
        }
    })
}
