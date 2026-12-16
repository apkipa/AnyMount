//! 0-KB pure-analytical HCA Type 56 ciphertext-only key recovery and zero-panic frame grammar
//! validator.
//!
//! Derives per-position byte priors directly from the HCA bitstream specification (sync word,
//! 9-bit `acceptable_noise_level`, 7-bit `evaluation_boundary`, 3-bit `delta_bits` + 6-bit
//! `scale_factors[0]`, bit-phase-exact 3/4-bit packed signed scale-factor deltas, bitrate-adapted
//! 0-bit bias in VLC spectral payloads, and trailing-zero padding alignment), then solves the
//! `cipher_init_56` 6-node XOR cycle via Viterbi DP and verifies candidates with strict zero-tail
//! HCA bitstream grammar checking (zero false positives).

pub const MASK56: u64 = (1u64 << 56) - 1;

const fn type56_nibble_row(seed: u8) -> [u8; 16] {
    let mul = ((seed & 1) << 3) | 5;
    let add = (seed & 0xE) | 1;
    let mut k = seed >> 4;
    let mut out = [0u8; 16];
    let mut i = 0;
    while i < 16 {
        k = (k.wrapping_mul(mul).wrapping_add(add)) & 0xF;
        out[i] = k;
        i += 1;
    }
    out
}

const fn make_rows() -> [[u8; 16]; 256] {
    let mut rows = [[0u8; 16]; 256];
    let mut s = 0usize;
    while s < 256 {
        rows[s] = type56_nibble_row(s as u8);
        s += 1;
    }
    rows
}

static ROWS: [[u8; 16]; 256] = make_rows();

pub fn cipher_table_for_key(keycode: u64) -> [u8; 256] {
    let q = if keycode != 0 {
        keycode.wrapping_sub(1)
    } else {
        0
    };
    let mut kc = [0u8; 7];
    for (i, slot) in kc.iter_mut().enumerate() {
        *slot = ((q >> (i * 8)) & 0xFF) as u8;
    }
    let seed = [
        kc[1],
        kc[1] ^ kc[6],
        kc[2] ^ kc[3],
        kc[2],
        kc[2] ^ kc[1],
        kc[3] ^ kc[4],
        kc[3],
        kc[3] ^ kc[2],
        kc[4] ^ kc[5],
        kc[4],
        kc[4] ^ kc[3],
        kc[5] ^ kc[6],
        kc[5],
        kc[5] ^ kc[4],
        kc[6] ^ kc[1],
        kc[6],
    ];
    let base_r = ROWS[kc[0] as usize];
    let mut base = [0u8; 256];
    for r in 0..16 {
        let base_c = ROWS[seed[r] as usize];
        let hi = base_r[r] << 4;
        for c in 0..16 {
            base[r * 16 + c] = hi | base_c[c];
        }
    }
    let mut table = [0u8; 256];
    let mut x = 0usize;
    let mut pos = 1usize;
    for _ in 0..256 {
        x = (x + 17) & 0xFF;
        if base[x] != 0 && base[x] != 0xFF {
            table[pos] = base[x];
            pos += 1;
        }
    }
    table[0] = 0;
    table[0xFF] = 0xFF;
    table
}

/// Computes the 64-bit modular inverse of an odd integer `a` via Newton-Raphson.
fn mod_inv_odd_u64(a: u64) -> u64 {
    let mut inv = 1u64;
    for _ in 0..6 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(a.wrapping_mul(inv)));
    }
    inv
}

/// Derives up to 4 candidate 56-bit `master_key`s from an observed `effective_key` and AWB `subkey`.
///
/// Exact (1 candidate) whenever `subkey` is `0` or even (`mult` is odd); 2 candidates when
/// `mult` has 1 trailing zero (e.g. `0x35ef`), 4 when 2 trailing zeros; empty when ambiguity > 4.
pub fn derive_master_key_candidates(effective_key: u64, subkey: u16) -> Vec<u64> {
    let eff = effective_key & MASK56;
    if eff == 0 {
        return Vec::new();
    }
    if subkey == 0 {
        return vec![eff];
    }
    let s = subkey as u64;
    let mult = (s << 16) | (((!subkey).wrapping_add(2)) as u64);
    if mult == 0 {
        return Vec::new();
    }
    let tz = mult.trailing_zeros();
    if tz > 2 {
        return Vec::new();
    }
    let low_mask = (1u64 << tz) - 1;
    if (eff & low_mask) != 0 {
        return Vec::new();
    }
    let odd_mult = mult >> tz;
    let inv = mod_inv_odd_u64(odd_mult);
    let known_bits = 56 - tz;
    let known_mask = (1u64 << known_bits) - 1;
    let base = (eff >> tz).wrapping_mul(inv) & known_mask;
    let n_cands = 1u64 << tz;
    let mut out = Vec::with_capacity(n_cands as usize);
    for hi in 0..n_cands {
        let cand = base | (hi << known_bits);
        if cand != 0 {
            out.push(cand);
        }
    }
    out
}

// ---------- Exact HCA header parser & zero-panic fast frame grammar validator ----------

const ATH_BASE_CURVE: [u8; 656] = [
    0x78, 0x5F, 0x56, 0x51, 0x4E, 0x4C, 0x4B, 0x49, 0x48, 0x48, 0x47, 0x46, 0x46, 0x45, 0x45, 0x45,
    0x44, 0x44, 0x44, 0x44, 0x43, 0x43, 0x43, 0x43, 0x43, 0x43, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42,
    0x42, 0x42, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x40, 0x40, 0x40, 0x40,
    0x40, 0x40, 0x40, 0x40, 0x40, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F,
    0x3F, 0x3F, 0x3F, 0x3E, 0x3E, 0x3E, 0x3E, 0x3E, 0x3E, 0x3D, 0x3D, 0x3D, 0x3D, 0x3D, 0x3D, 0x3D,
    0x3C, 0x3C, 0x3C, 0x3C, 0x3C, 0x3C, 0x3C, 0x3C, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B,
    0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B,
    0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3B, 0x3C, 0x3C, 0x3C, 0x3C, 0x3C, 0x3C, 0x3C, 0x3C,
    0x3D, 0x3D, 0x3D, 0x3D, 0x3D, 0x3D, 0x3D, 0x3D, 0x3E, 0x3E, 0x3E, 0x3E, 0x3E, 0x3E, 0x3E, 0x3F,
    0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F, 0x3F,
    0x3F, 0x3F, 0x3F, 0x3F, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40,
    0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x40, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41,
    0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41,
    0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42,
    0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x43, 0x43, 0x43,
    0x43, 0x43, 0x43, 0x43, 0x43, 0x43, 0x43, 0x43, 0x43, 0x43, 0x43, 0x43, 0x43, 0x43, 0x44, 0x44,
    0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x44, 0x45, 0x45, 0x45, 0x45,
    0x45, 0x45, 0x45, 0x45, 0x45, 0x45, 0x45, 0x45, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46, 0x46,
    0x46, 0x46, 0x47, 0x47, 0x47, 0x47, 0x47, 0x47, 0x47, 0x47, 0x47, 0x47, 0x48, 0x48, 0x48, 0x48,
    0x48, 0x48, 0x48, 0x48, 0x49, 0x49, 0x49, 0x49, 0x49, 0x49, 0x49, 0x49, 0x4A, 0x4A, 0x4A, 0x4A,
    0x4A, 0x4A, 0x4A, 0x4A, 0x4B, 0x4B, 0x4B, 0x4B, 0x4B, 0x4B, 0x4B, 0x4C, 0x4C, 0x4C, 0x4C, 0x4C,
    0x4C, 0x4D, 0x4D, 0x4D, 0x4D, 0x4D, 0x4D, 0x4E, 0x4E, 0x4E, 0x4E, 0x4E, 0x4E, 0x4F, 0x4F, 0x4F,
    0x4F, 0x4F, 0x4F, 0x50, 0x50, 0x50, 0x50, 0x50, 0x51, 0x51, 0x51, 0x51, 0x51, 0x52, 0x52, 0x52,
    0x52, 0x52, 0x53, 0x53, 0x53, 0x53, 0x54, 0x54, 0x54, 0x54, 0x54, 0x55, 0x55, 0x55, 0x55, 0x56,
    0x56, 0x56, 0x56, 0x57, 0x57, 0x57, 0x57, 0x57, 0x58, 0x58, 0x58, 0x59, 0x59, 0x59, 0x59, 0x5A,
    0x5A, 0x5A, 0x5A, 0x5B, 0x5B, 0x5B, 0x5B, 0x5C, 0x5C, 0x5C, 0x5D, 0x5D, 0x5D, 0x5D, 0x5E, 0x5E,
    0x5E, 0x5F, 0x5F, 0x5F, 0x60, 0x60, 0x60, 0x61, 0x61, 0x61, 0x61, 0x62, 0x62, 0x62, 0x63, 0x63,
    0x63, 0x64, 0x64, 0x64, 0x65, 0x65, 0x66, 0x66, 0x66, 0x67, 0x67, 0x67, 0x68, 0x68, 0x68, 0x69,
    0x69, 0x6A, 0x6A, 0x6A, 0x6B, 0x6B, 0x6B, 0x6C, 0x6C, 0x6D, 0x6D, 0x6D, 0x6E, 0x6E, 0x6F, 0x6F,
    0x70, 0x70, 0x70, 0x71, 0x71, 0x72, 0x72, 0x73, 0x73, 0x73, 0x74, 0x74, 0x75, 0x75, 0x76, 0x76,
    0x77, 0x77, 0x78, 0x78, 0x78, 0x79, 0x79, 0x7A, 0x7A, 0x7B, 0x7B, 0x7C, 0x7C, 0x7D, 0x7D, 0x7E,
    0x7E, 0x7F, 0x7F, 0x80, 0x80, 0x81, 0x81, 0x82, 0x83, 0x83, 0x84, 0x84, 0x85, 0x85, 0x86, 0x86,
    0x87, 0x88, 0x88, 0x89, 0x89, 0x8A, 0x8A, 0x8B, 0x8C, 0x8C, 0x8D, 0x8D, 0x8E, 0x8F, 0x8F, 0x90,
    0x90, 0x91, 0x92, 0x92, 0x93, 0x94, 0x94, 0x95, 0x95, 0x96, 0x97, 0x97, 0x98, 0x99, 0x99, 0x9A,
    0x9B, 0x9B, 0x9C, 0x9D, 0x9D, 0x9E, 0x9F, 0xA0, 0xA0, 0xA1, 0xA2, 0xA2, 0xA3, 0xA4, 0xA5, 0xA5,
    0xA6, 0xA7, 0xA7, 0xA8, 0xA9, 0xAA, 0xAA, 0xAB, 0xAC, 0xAD, 0xAE, 0xAE, 0xAF, 0xB0, 0xB1, 0xB1,
    0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xBA, 0xBB, 0xBC, 0xBD, 0xBE, 0xBF,
    0xC0, 0xC1, 0xC1, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xC9, 0xCA, 0xCB, 0xCC, 0xCD,
    0xCE, 0xCF, 0xD0, 0xD1, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xDB, 0xDC, 0xDD,
    0xDE, 0xDF, 0xE0, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xEB, 0xED, 0xEE,
    0xEF, 0xF0, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF7, 0xF8, 0xF9, 0xFA, 0xFB, 0xFC, 0xFD, 0xFF, 0xFF,
];

const INVERT_TABLE: [u8; 66] = [
    14, 14, 14, 14, 14, 14, 13, 13, 13, 13, 13, 13, 12, 12, 12, 12, 12, 12, 11, 11, 11, 11, 11, 11,
    10, 10, 10, 10, 10, 10, 10, 9, 9, 9, 9, 9, 9, 8, 8, 8, 8, 8, 8, 7, 6, 6, 5, 4, 4, 4, 3, 3, 3,
    2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1,
];

const MAX_BIT_TABLE: [u8; 16] = [0, 2, 3, 3, 4, 4, 4, 4, 5, 6, 7, 8, 9, 10, 11, 12];
const DEQ_USED_BASE: [u8; 16] = [0, 1, 2, 2, 3, 3, 3, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const DEQ_USED_THRESH: [u8; 16] = [1, 2, 6, 2, 14, 10, 6, 2, 2, 2, 2, 2, 2, 2, 2, 2];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChanType {
    Discrete,
    StereoPrimary,
    StereoSecondary,
}

pub struct HcaHeaderMeta {
    pub version: u16,
    pub header_size: usize,
    pub channels: usize,
    pub frame_size: usize,
    pub frame_count: usize,
    pub ciph_type: u16,
    min_res: u8,
    max_res: u8,
    hfr_group_count: usize,
    chan_types: [ChanType; 16],
    coded_counts: [usize; 16],
    ath_curve: [u8; 128],
}

pub fn parse_hca_header_meta(header: &[u8]) -> Option<HcaHeaderMeta> {
    if header.len() < 16 {
        return None;
    }
    let tag0 = [
        header[0] & 0x7F,
        header[1] & 0x7F,
        header[2] & 0x7F,
        header[3] & 0x7F,
    ];
    if &tag0 != b"HCA\0" {
        return None;
    }
    let version = u16::from_be_bytes([header[4], header[5]]);
    let header_size = u16::from_be_bytes([header[6], header[7]]) as usize;
    if header_size > header.len() || header_size < 16 {
        return None;
    }
    let h = &header[..header_size - 2];
    let mut pos = 8usize;
    let mut channels = 0usize;
    let mut sample_rate = 0u32;
    let mut frame_count = 0usize;
    let mut frame_size = 0usize;
    let mut min_res = 0u8;
    let mut max_res = 15u8;
    let mut track_count = 1usize;
    let mut channel_config = 0usize;
    let mut total_band_count = 0usize;
    let mut base_band_count = 0usize;
    let mut stereo_band_count = 0usize;
    let mut bands_per_hfr = 0usize;
    let mut ciph_type = 0u16;
    let mut ath_type = if version < 0x0200 { 1u16 } else { 0u16 };

    while pos + 4 <= h.len() {
        let tag = [
            h[pos] & 0x7F,
            h[pos + 1] & 0x7F,
            h[pos + 2] & 0x7F,
            h[pos + 3] & 0x7F,
        ];
        pos += 4;
        match &tag {
            b"fmt\0" => {
                if pos + 12 > h.len() {
                    return None;
                }
                channels = h[pos] as usize;
                sample_rate = ((h[pos + 1] as u32) << 16)
                    | ((h[pos + 2] as u32) << 8)
                    | (h[pos + 3] as u32);
                frame_count = u32::from_be_bytes(h[pos + 4..pos + 8].try_into().ok()?) as usize;
                pos += 12;
            }
            b"comp" => {
                if pos + 12 > h.len() {
                    return None;
                }
                frame_size = u16::from_be_bytes([h[pos], h[pos + 1]]) as usize;
                min_res = h[pos + 2];
                max_res = h[pos + 3];
                track_count = h[pos + 4] as usize;
                channel_config = h[pos + 5] as usize;
                total_band_count = h[pos + 6] as usize;
                base_band_count = h[pos + 7] as usize;
                stereo_band_count = h[pos + 8] as usize;
                bands_per_hfr = h[pos + 9] as usize;
                pos += 12;
            }
            b"dec\0" => {
                if pos + 8 > h.len() {
                    return None;
                }
                frame_size = u16::from_be_bytes([h[pos], h[pos + 1]]) as usize;
                min_res = h[pos + 2];
                max_res = h[pos + 3];
                total_band_count = h[pos + 4] as usize + 1;
                base_band_count = h[pos + 5] as usize + 1;
                track_count = (h[pos + 6] >> 4) as usize;
                channel_config = (h[pos + 6] & 0x0F) as usize;
                let stereo_type = h[pos + 7];
                if stereo_type == 0 {
                    base_band_count = total_band_count;
                }
                stereo_band_count = total_band_count.saturating_sub(base_band_count);
                bands_per_hfr = 0;
                pos += 8;
            }
            b"vbr\0" => pos += 4,
            b"ath\0" => {
                if pos + 2 > h.len() {
                    return None;
                }
                ath_type = u16::from_be_bytes([h[pos], h[pos + 1]]);
                pos += 2;
            }
            b"loop" => pos += 12,
            b"ciph" => {
                if pos + 2 > h.len() {
                    return None;
                }
                ciph_type = u16::from_be_bytes([h[pos], h[pos + 1]]);
                pos += 2;
            }
            b"rva\0" => pos += 4,
            b"comm" => {
                if pos >= h.len() {
                    break;
                }
                pos += 1 + h[pos] as usize;
            }
            b"pad\0" => break,
            _ => break,
        }
    }
    if channels == 0 || channels > 16 || frame_size < 8 || track_count == 0 {
        return None;
    }
    let hfr_group_count = if bands_per_hfr > 0 {
        total_band_count
            .saturating_sub(base_band_count + stereo_band_count)
            .div_ceil(bands_per_hfr)
    } else {
        0
    };
    let mut chan_types = [ChanType::Discrete; 16];
    let cpt = channels / track_count;
    if stereo_band_count > 0 && cpt > 1 {
        for t in 0..track_count {
            let s = t * cpt;
            chan_types[s] = ChanType::StereoPrimary;
            chan_types[s + 1] = ChanType::StereoSecondary;
            match cpt {
                4 if channel_config == 0 => {
                    chan_types[s + 2] = ChanType::StereoPrimary;
                    chan_types[s + 3] = ChanType::StereoSecondary;
                }
                5 if channel_config <= 2 => {
                    chan_types[s + 3] = ChanType::StereoPrimary;
                    chan_types[s + 4] = ChanType::StereoSecondary;
                }
                6 | 7 => {
                    chan_types[s + 4] = ChanType::StereoPrimary;
                    chan_types[s + 5] = ChanType::StereoSecondary;
                }
                8 => {
                    chan_types[s + 4] = ChanType::StereoPrimary;
                    chan_types[s + 5] = ChanType::StereoSecondary;
                    chan_types[s + 6] = ChanType::StereoPrimary;
                    chan_types[s + 7] = ChanType::StereoSecondary;
                }
                _ => {}
            }
        }
    }
    let mut coded_counts = [0usize; 16];
    for c in 0..channels {
        coded_counts[c] = if chan_types[c] == ChanType::StereoSecondary {
            base_band_count
        } else {
            base_band_count + stereo_band_count
        };
    }
    let mut ath_curve = [0u8; 128];
    if ath_type == 1 {
        let mut acc = 0u32;
        for i in 0..128 {
            acc = acc.wrapping_add(sample_rate);
            let idx = (acc >> 13) as usize;
            if idx >= 654 {
                ath_curve[i..].fill(0xFF);
                break;
            }
            ath_curve[i] = ATH_BASE_CURVE[idx];
        }
    }
    Some(HcaHeaderMeta {
        version,
        header_size,
        channels,
        frame_size,
        frame_count,
        ciph_type,
        min_res,
        max_res,
        hfr_group_count,
        chan_types,
        coded_counts,
        ath_curve,
    })
}

struct TableBitReader<'a> {
    data: &'a [u8],
    table: &'a [u8; 256],
    bit_pos: usize,
    bit_end: usize,
}

impl<'a> TableBitReader<'a> {
    #[inline(always)]
    fn new(frame: &'a [u8], table: &'a [u8; 256]) -> Self {
        Self {
            data: frame,
            table,
            bit_pos: 16,
            bit_end: (frame.len().saturating_sub(2)) * 8,
        }
    }

    #[inline(always)]
    fn read(&mut self, n: usize) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        if self.bit_pos + n > self.bit_end {
            return None;
        }
        let mut out = 0u32;
        let mut rem = n;
        while rem > 0 {
            let bi = self.bit_pos >> 3;
            let bit = self.bit_pos & 7;
            let take = rem.min(8 - bit);
            let b = self.table[self.data[bi] as usize];
            let shift = 8 - bit - take;
            let val = ((b >> shift) & (((1u16 << take) - 1) as u8)) as u32;
            out = (out << take) | val;
            self.bit_pos += take;
            rem -= take;
        }
        Some(out)
    }

    #[inline(always)]
    fn peek(&self, n: usize) -> u32 {
        if n == 0 {
            return 0;
        }
        let mut out = 0u32;
        let mut pos = self.bit_pos;
        let mut rem = n;
        while rem > 0 {
            if pos >= self.bit_end {
                out <<= rem;
                break;
            }
            let bi = pos >> 3;
            let bit = pos & 7;
            let take = rem.min(8 - bit);
            let b = self.table[self.data[bi] as usize];
            let shift = 8 - bit - take;
            let val = ((b >> shift) & (((1u16 << take) - 1) as u8)) as u32;
            out = (out << take) | val;
            pos += take;
            rem -= take;
        }
        out
    }

    #[inline(always)]
    fn tail_is_zero(&self) -> bool {
        let mut pos = self.bit_pos;
        if pos < self.bit_end && (pos & 7) != 0 {
            let b = self.table[self.data[pos >> 3] as usize];
            let rem = 8 - (pos & 7);
            let mask = ((1u16 << rem) - 1) as u8;
            if (b & mask) != 0 {
                return false;
            }
            pos += rem;
        }
        let byte_end = self.bit_end >> 3;
        let mut bi = pos >> 3;
        while bi < byte_end {
            if self.table[self.data[bi] as usize] != 0 {
                return false;
            }
            bi += 1;
        }
        true
    }
}

fn frame_grammar_perfect(meta: &HcaHeaderMeta, frame: &[u8], table: &[u8; 256]) -> bool {
    if frame.len() < 8 || frame[0] != 0xFF || frame[1] != 0xFF {
        return false;
    }
    let mut br = TableBitReader::new(frame, table);
    let Some(anl) = br.read(9) else { return false };
    let Some(eb) = br.read(7) else { return false };
    let packed_noise = (anl << 8).wrapping_sub(eb);

    let mut resolutions = [[0u8; 128]; 16];
    for (ch, ch_res) in resolutions.iter_mut().enumerate().take(meta.channels) {
        let Some(delta_bits) = br.read(3) else {
            return false;
        };
        let delta_bits = delta_bits as usize;
        let extra = if meta.chan_types[ch] == ChanType::StereoSecondary
            || meta.hfr_group_count == 0
            || meta.version <= 0x0200
        {
            0
        } else {
            meta.hfr_group_count
        };
        let cs_count = meta.coded_counts[ch] + extra;
        if cs_count > 128 {
            return false;
        }
        let mut sf = [0u8; 128];
        if delta_bits == 0 {
            // silent channel
        } else if delta_bits >= 6 {
            for s in sf.iter_mut().take(cs_count) {
                let Some(v) = br.read(6) else { return false };
                *s = v as u8;
            }
        } else {
            let esc = (1u32 << delta_bits) - 1;
            let Some(mut val) = br.read(6) else {
                return false;
            };
            sf[0] = val as u8;
            for s in sf.iter_mut().take(cs_count).skip(1) {
                let Some(d) = br.read(delta_bits) else {
                    return false;
                };
                if d == esc {
                    let Some(nv) = br.read(6) else { return false };
                    val = nv;
                } else {
                    let cand = val as i32 + d as i32 - (esc >> 1) as i32;
                    if !(0..64).contains(&cand) {
                        return false;
                    }
                    val = cand as u32;
                }
                *s = val as u8;
            }
        }

        if meta.chan_types[ch] == ChanType::StereoSecondary {
            if meta.version <= 0x0200 {
                let v = br.peek(4);
                if v < 15 && br.read(4 + 7 * 4).is_none() {
                    return false;
                }
            } else {
                let Some(mut v) = br.read(4) else {
                    return false;
                };
                if v < 15 {
                    let Some(db) = br.read(2) else { return false };
                    if db == 3 {
                        if br.read(7 * 4).is_none() {
                            return false;
                        }
                    } else {
                        let max_d = (2u32 << db) - 1;
                        let w = (db + 1) as usize;
                        for _ in 1..8 {
                            let Some(d) = br.read(w) else { return false };
                            if d == max_d {
                                let Some(nv) = br.read(4) else { return false };
                                v = nv;
                            } else {
                                let nv = (v as u8)
                                    .wrapping_sub((max_d >> 1) as u8)
                                    .wrapping_add(d as u8);
                                if nv > 15 {
                                    return false;
                                }
                                v = nv as u32;
                            }
                        }
                    }
                }
            }
        } else if meta.version <= 0x0200
            && meta.hfr_group_count > 0
            && br.read(meta.hfr_group_count * 6).is_none()
        {
            return false;
        }

        for i in 0..meta.coded_counts[ch] {
            let s = sf[i];
            if s == 0 {
                ch_res[i] = 0;
            } else {
                let nl = meta.ath_curve[i] as i32
                    + ((packed_noise.wrapping_add(i as u32) >> 8) as i32);
                let cp = nl + 1 - ((5 * s as i32) >> 1);
                let r = match cp {
                    ..0 => 15,
                    0..=65 => INVERT_TABLE[cp as usize],
                    _ => 0,
                };
                ch_res[i] = r.clamp(meta.min_res, meta.max_res);
            }
        }
    }

    for _sub in 0..8 {
        for (ch, ch_res) in resolutions.iter().enumerate().take(meta.channels) {
            let cc = meta.coded_counts[ch];
            for &res_u8 in ch_res.iter().take(cc) {
                let res = res_u8 as usize;
                let bits = MAX_BIT_TABLE[res] as usize;
                if bits == 0 {
                    continue;
                }
                let code = br.peek(bits);
                let used = DEQ_USED_BASE[res] as usize
                    + usize::from(code >= DEQ_USED_THRESH[res] as u32);
                br.bit_pos += used;
                if br.bit_pos > br.bit_end {
                    return false;
                }
            }
        }
    }

    br.tail_is_zero()
}

/// Strictly validates `effective_key` across all provided non-empty HCA frames.
pub fn validate_key_strict(meta: &HcaHeaderMeta, frames: &[&[u8]], effective_key: u64) -> bool {
    if frames.is_empty() {
        return false;
    }
    let table = cipher_table_for_key(effective_key);
    frames
        .iter()
        .all(|f| frame_grammar_perfect(meta, f, &table))
}

// ---------- Bitrate-Adaptive 0-KB Pure Analytical Prior ----------

#[derive(Clone, Copy)]
enum AnchorKind {
    Absolute(usize),
    Suffix(usize),
    BodyRange { start: usize, end_margin: usize },
}

struct AnalyticalFeature {
    kind: AnchorKind,
    weight: f64,
    log_p: [f64; 256],
    log_high: [f64; 16],
}

fn normalize_log(probs: &[f64; 256]) -> ([f64; 256], [f64; 16]) {
    let sum: f64 = probs.iter().sum();
    let mut log_p = [0.0f64; 256];
    let mut log_high = [0.0f64; 16];
    let eps = 1e-6;
    let norm = sum + 256.0 * eps;
    for i in 0..256 {
        log_p[i] = ((probs[i] + eps) / norm).ln();
    }
    for h in 0..16 {
        let mut hs = 0.0;
        for l in 0..16 {
            hs += probs[h * 16 + l] + eps;
        }
        log_high[h] = (hs / norm).ln();
    }
    (log_p, log_high)
}

fn analytical_sf_delta_byte(byte_idx: usize, w3: f64, w4: f64) -> [f64; 256] {
    let p3: [f64; 8] = [0.035, 0.10, 0.22, 0.28, 0.21, 0.085, 0.035, 0.035];
    let mut p4 = [0.0f64; 16];
    {
        let mut s = 0.0;
        for (d, slot) in p4.iter_mut().take(15).enumerate() {
            let v = (-((d as f64 - 7.0).abs()) / 2.2).exp();
            *slot = v;
            s += v;
        }
        for slot in p4.iter_mut().take(15) {
            *slot = *slot / s * 0.97;
        }
        p4[15] = 0.03;
    }

    let dist_for_width = |w: usize, sym_p: &[f64], bit_start_in_deltas: isize| -> [f64; 256] {
        let mut out = [0.0f64; 256];
        let mut bit = 0usize;
        let mut segments: Vec<(usize, usize, usize)> = Vec::new();
        if bit_start_in_deltas == -1 {
            segments.push((0, 99, 1));
            bit = 1;
        }
        while bit < 8 {
            let gbit = (bit_start_in_deltas + bit as isize) as usize;
            let sym_off = gbit % w;
            let take = (w - sym_off).min(8 - bit);
            segments.push((bit, sym_off, take));
            bit += take;
        }
        let mut seg_probs: Vec<(usize, usize, Vec<f64>)> = Vec::new();
        for &(bstart, soff, take) in &segments {
            let nvals = 1usize << take;
            let mut mp = vec![0.0f64; nvals];
            if soff == 99 {
                mp[0] = 0.5;
                mp[1] = 0.5;
            } else {
                let shift = w - soff - take;
                let mask = nvals - 1;
                for (sym, &p) in sym_p.iter().enumerate() {
                    mp[(sym >> shift) & mask] += p;
                }
            }
            seg_probs.push((bstart, take, mp));
        }
        for (b, slot) in out.iter_mut().enumerate() {
            let mut prob = 1.0;
            for &(bstart, take, ref mp) in &seg_probs {
                let shift = 8 - bstart - take;
                let val = (b >> shift) & ((1 << take) - 1);
                prob *= mp[val];
            }
            *slot = prob;
        }
        out
    };

    let bit_start = ((byte_idx - 5) * 8) as isize - 1;
    let d3 = dist_for_width(3, &p3, bit_start);
    let d4 = dist_for_width(4, &p4, bit_start);
    let wu = (1.0 - w3 - w4).max(0.02);
    let mut mix = [0.0f64; 256];
    for b in 0..256 {
        mix[b] = w3 * d3[b] + w4 * d4[b] + wu / 256.0;
    }
    mix
}

fn build_analytical_model(meta: &HcaHeaderMeta, mode: u8) -> Vec<AnalyticalFeature> {
    let mut feats = Vec::new();
    let frame_size = meta.frame_size;
    let coded_count = meta.coded_counts[0];
    let bps = (frame_size as f64 * 8.0) / (1024.0 * meta.channels as f64);

    let (b2_center, b2_sigma, w3, w4, body_w) = if mode == 0 {
        let c = (100.0 - 7.5 * bps).clamp(48.0, 108.0);
        (c, 16.0, 0.86, 0.09, 0.012)
    } else {
        let c = (92.0 - 8.5 * bps).clamp(40.0, 112.0);
        (c, 28.0, 0.56, 0.34, 0.005)
    };

    {
        let mut p = [0.0f64; 256];
        p[0] = 0.008;
        for (b, slot) in p.iter_mut().enumerate().take(128).skip(1) {
            let z = (b as f64 - b2_center) / b2_sigma;
            *slot = (-0.5 * z * z).exp() + 0.006;
        }
        let (log_p, log_high) = normalize_log(&p);
        feats.push(AnalyticalFeature {
            kind: AnchorKind::Absolute(2),
            weight: 3.5,
            log_p,
            log_high,
        });
    }

    {
        let mut p = [0.0f64; 256];
        for (b, slot) in p.iter_mut().enumerate() {
            let eb = (b & 0x7F) as f64;
            *slot = (-eb / 42.0).exp() + 0.03;
        }
        let (log_p, log_high) = normalize_log(&p);
        feats.push(AnalyticalFeature {
            kind: AnchorKind::Absolute(3),
            weight: 1.5,
            log_p,
            log_high,
        });
    }

    {
        let mut p = [0.0f64; 256];
        let db_weights = [0.006, 0.004, 0.02, w3, w4, 0.015, 0.008, 0.0];
        for (db, &db_w) in db_weights.iter().enumerate().take(7) {
            for sf_hi in 0..32usize {
                let b = (db << 5) | sf_hi;
                let sf_w = if db == 0 {
                    if sf_hi == 0 { 1.0 } else { 0.01 }
                } else {
                    let z = (sf_hi as f64 - 25.5) / 7.0;
                    (-0.5 * z * z).exp() + 0.025
                };
                p[b] = db_w * sf_w;
            }
        }
        let (log_p, log_high) = normalize_log(&p);
        feats.push(AnalyticalFeature {
            kind: AnchorKind::Absolute(4),
            weight: 3.5,
            log_p,
            log_high,
        });
    }

    let sf_bytes = ((coded_count.saturating_sub(1)) * 3 / 8).clamp(3, 44);
    for k in 0..sf_bytes {
        let pos = 5 + k;
        if pos >= frame_size.saturating_sub(4) {
            break;
        }
        let p = analytical_sf_delta_byte(pos, w3, w4);
        let decay = (-0.045 * (k as f64)).exp();
        let (log_p, log_high) = normalize_log(&p);
        feats.push(AnalyticalFeature {
            kind: AnchorKind::Absolute(pos),
            weight: 1.4 * decay,
            log_p,
            log_high,
        });
    }

    {
        let mut p = [0.0f64; 256];
        let p0 = (0.56 - 0.014 * bps + if meta.channels == 1 { 0.015 } else { 0.0 })
            .clamp(0.508, 0.585);
        let p1 = 1.0 - p0;
        for (b, slot) in p.iter_mut().enumerate() {
            let ones = b.count_ones() as i32;
            *slot = p0.powi(8 - ones) * p1.powi(ones);
        }
        let (log_p, log_high) = normalize_log(&p);
        feats.push(AnalyticalFeature {
            kind: AnchorKind::BodyRange {
                start: 5 + sf_bytes,
                end_margin: 6,
            },
            weight: body_w,
            log_p,
            log_high,
        });
    }

    for (idx, &margin) in [3usize, 4, 5, 6].iter().enumerate() {
        if frame_size <= margin + 6 {
            continue;
        }
        let mut p = [0.0f64; 256];
        let tail_strength = 0.65f64.powi(idx as i32);
        p[0] = 0.30 * tail_strength + 0.01;
        for (b, slot) in p.iter_mut().enumerate().skip(1) {
            let tz = b.trailing_zeros() as i32;
            let ones = b.count_ones() as i32;
            let base = 0.52f64.powi(8 - ones) * 0.48f64.powi(ones);
            let tz_boost = 1.0 + tail_strength * 0.25 * (1.8f64.powi(tz));
            *slot = base * tz_boost;
        }
        let (log_p, log_high) = normalize_log(&p);
        feats.push(AnalyticalFeature {
            kind: AnchorKind::Suffix(margin),
            weight: 1.0 * tail_strength,
            log_p,
            log_high,
        });
    }

    feats
}

struct Scores {
    values: Vec<f64>,
    high: [[f64; 16]; 256],
}

fn score_frames(model: &[AnalyticalFeature], frames: &[&[u8]]) -> Scores {
    let mut values = vec![0.0f64; 256 * 256];
    let mut high = [[0.0f64; 16]; 256];
    for feat in model {
        let mut counts = [0u32; 256];
        match feat.kind {
            AnchorKind::Absolute(pos) => {
                for f in frames {
                    if pos >= 2 && pos + 2 < f.len() {
                        counts[f[pos] as usize] += 1;
                    }
                }
            }
            AnchorKind::Suffix(margin) => {
                for f in frames {
                    if f.len() > margin + 2 {
                        counts[f[f.len() - margin] as usize] += 1;
                    }
                }
            }
            AnchorKind::BodyRange { start, end_margin } => {
                for f in frames {
                    if f.len() > start + end_margin {
                        for &b in &f[start..f.len() - end_margin] {
                            counts[b as usize] += 1;
                        }
                    }
                }
            }
        }
        for (c, &cnt) in counts.iter().enumerate() {
            if cnt == 0 {
                continue;
            }
            let scale = feat.weight * (cnt as f64);
            let row = &mut values[c * 256..(c + 1) * 256];
            for (dst, &lp) in row.iter_mut().zip(feat.log_p.iter()) {
                *dst += scale * lp;
            }
            for (dst, &lh) in high[c].iter_mut().zip(feat.log_high.iter()) {
                *dst += scale * lh;
            }
        }
    }
    Scores { values, high }
}

fn backward_shuffler(zero_loc: u8, ff_loc: u8) -> [u8; 256] {
    let mut raw = [0u8; 256];
    let mut loc = 0usize;
    let mut pos = 1usize;
    for _ in 0..256 {
        loc = (loc + 17) & 0xFF;
        if loc != zero_loc as usize && loc != ff_loc as usize {
            raw[pos] = loc as u8;
            pos += 1;
        }
    }
    raw
}

#[derive(Clone, Copy)]
struct Layout {
    score: f64,
    q0: u8,
    zero_loc: u8,
    ff_loc: u8,
}

fn find_ranked_layouts(frames: &[&[u8]], scores: &Scores, strict_b2: bool) -> Vec<Layout> {
    let mut byte2 = [false; 256];
    let mut byte4 = [false; 256];
    for f in frames {
        if f.len() > 6 {
            byte2[f[2] as usize] = true;
            byte4[f[4] as usize] = true;
        }
    }
    let mut layouts = Vec::new();
    for q0 in 0..=255u8 {
        let upper = ROWS[q0 as usize];
        let zero_row = upper.iter().position(|&v| v == 0).unwrap() as u8;
        let ff_row = upper.iter().position(|&v| v == 15).unwrap() as u8;
        for zc in 0..16u8 {
            let zloc = zero_row * 16 + zc;
            for fc in 0..16u8 {
                let floc = ff_row * 16 + fc;
                let raw = backward_shuffler(zloc, floc);
                let mut ok = true;
                for c in 1..255usize {
                    if !byte2[c] && !byte4[c] {
                        continue;
                    }
                    let hi = upper[(raw[c] >> 4) as usize];
                    if (strict_b2 && byte2[c] && hi >= 8) || (byte4[c] && hi >= 14) {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    let mut sc = 0.0;
                    for c in 1..255usize {
                        sc += scores.high[c][upper[(raw[c] >> 4) as usize] as usize];
                    }
                    layouts.push(Layout {
                        score: sc,
                        q0,
                        zero_loc: zloc,
                        ff_loc: floc,
                    });
                }
            }
        }
    }
    layouts.sort_by(|a, b| b.score.total_cmp(&a.score));
    layouts
}

fn solve_cycle_top_k(scores: &Scores, layout: Layout, k_limit: usize) -> Vec<[u8; 6]> {
    let upper = ROWS[layout.q0 as usize];
    let raw = backward_shuffler(layout.zero_loc, layout.ff_loc);
    let mut by_row: [Vec<u8>; 16] = std::array::from_fn(|_| Vec::with_capacity(16));
    for c in 1..255u8 {
        by_row[(raw[c as usize] >> 4) as usize].push(c);
    }

    let mut row_ll = [[0.0f64; 256]; 16];
    for r in 0..16 {
        let hi = (upper[r] as usize) * 16;
        for s in 0..256 {
            let mut sum = 0.0;
            for &c in &by_row[r] {
                let col = (raw[c as usize] & 0x0F) as usize;
                let plain = hi + ROWS[s][col] as usize;
                sum += scores.values[(c as usize) * 256 + plain];
            }
            row_ll[r][s] = sum;
        }
    }
    let zr = (layout.zero_loc >> 4) as usize;
    let zc = (layout.zero_loc & 0x0F) as usize;
    let fr = (layout.ff_loc >> 4) as usize;
    let fc = (layout.ff_loc & 0x0F) as usize;
    for s in 0..256 {
        if ROWS[s][zc] != 0 {
            row_ll[zr][s] = f64::NEG_INFINITY;
        }
        if ROWS[s][fc] != 15 {
            row_ll[fr][s] = f64::NEG_INFINITY;
        }
    }

    let unary_idx = [0usize, 3, 6, 9, 12, 15];
    let mut edges = [[0.0f64; 256]; 6];
    edges[0] = row_ll[4];
    edges[4] = row_ll[11];
    for d in 0..256 {
        edges[1][d] = row_ll[2][d] + row_ll[7][d];
        edges[2][d] = row_ll[5][d] + row_ll[10][d];
        edges[3][d] = row_ll[8][d] + row_ll[13][d];
        edges[5][d] = row_ll[1][d] + row_ll[14][d];
    }

    let support = |arr: &[f64; 256]| -> Vec<u8> {
        (0..256)
            .filter(|&i| arr[i].is_finite())
            .map(|i| i as u8)
            .collect()
    };
    let u_sup: [Vec<u8>; 6] = std::array::from_fn(|i| support(&row_ll[unary_idx[i]]));
    let e_sup: [Vec<u8>; 6] = std::array::from_fn(|i| support(&edges[i]));

    let start = (0..6).min_by_key(|&i| u_sup[i].len()).unwrap();
    let rot_u: [&[f64; 256]; 6] = std::array::from_fn(|i| &row_ll[unary_idx[(start + i) % 6]]);
    let rot_e: [&[f64; 256]; 6] = std::array::from_fn(|i| &edges[(start + i) % 6]);
    let rot_us: [&Vec<u8>; 6] = std::array::from_fn(|i| &u_sup[(start + i) % 6]);
    let rot_es: [&Vec<u8>; 6] = std::array::from_fn(|i| &e_sup[(start + i) % 6]);

    let mut winners: Vec<(f64, [u8; 6])> = Vec::new();
    for &first in rot_us[0] {
        let mut prev = [f64::NEG_INFINITY; 256];
        for &second in rot_us[1] {
            let e = rot_e[0][(first ^ second) as usize];
            if e.is_finite() {
                prev[second as usize] = rot_u[0][first as usize] + rot_u[1][second as usize] + e;
            }
        }
        let mut back = [[0u8; 256]; 4];
        let mut ok = true;
        for stage in 1..5 {
            let mut next = [f64::NEG_INFINITY; 256];
            let active_prev: Vec<u8> = (0..256)
                .filter(|&v| prev[v].is_finite())
                .map(|v| v as u8)
                .collect();
            if active_prev.is_empty() {
                ok = false;
                break;
            }
            if rot_es[stage].len() < rot_us[stage + 1].len() {
                let mut allowed = [false; 256];
                for &v in rot_us[stage + 1] {
                    allowed[v as usize] = true;
                }
                for &old in &active_prev {
                    let po = prev[old as usize];
                    for &diff in rot_es[stage] {
                        let val = old ^ diff;
                        if !allowed[val as usize] {
                            continue;
                        }
                        let sc = po + rot_e[stage][diff as usize];
                        if sc > next[val as usize] {
                            next[val as usize] = sc;
                            back[stage - 1][val as usize] = old;
                        }
                    }
                }
            } else {
                for &val in rot_us[stage + 1] {
                    let mut best_v = f64::NEG_INFINITY;
                    let mut best_old = 0u8;
                    for &old in &active_prev {
                        let sc = prev[old as usize] + rot_e[stage][(old ^ val) as usize];
                        if sc > best_v {
                            best_v = sc;
                            best_old = old;
                        }
                    }
                    next[val as usize] = best_v;
                    back[stage - 1][val as usize] = best_old;
                }
            }
            for v in 0..256 {
                prev[v] = next[v] + rot_u[stage + 1][v];
            }
        }
        if !ok {
            continue;
        }
        for &last in rot_us[5] {
            let close = rot_e[5][(last ^ first) as usize];
            if !prev[last as usize].is_finite() || !close.is_finite() {
                continue;
            }
            let sc = prev[last as usize] + close;
            if winners.len() < k_limit || sc > winners.last().unwrap().0 {
                let mut rvals = [0u8; 6];
                rvals[0] = first;
                rvals[5] = last;
                let mut cur = last;
                for st in (0..4).rev() {
                    cur = back[st][cur as usize];
                    rvals[st + 1] = cur;
                }
                let mut vals = [0u8; 6];
                for i in 0..6 {
                    vals[(start + i) % 6] = rvals[i];
                }
                if !winners.iter().any(|(_, v)| *v == vals) {
                    winners.push((sc, vals));
                    winners.sort_by(|a, b| b.0.total_cmp(&a.0));
                    winners.truncate(k_limit);
                }
            }
        }
    }
    winners.into_iter().map(|(_, v)| v).collect()
}

fn key_from_q(q0: u8, q16: [u8; 6]) -> u64 {
    let mut q = q0 as u64;
    for (i, &byte) in q16.iter().enumerate() {
        q |= (byte as u64) << ((i + 1) * 8);
    }
    (q.wrapping_add(1)) & MASK56
}

fn refine_grammar(
    meta: &HcaHeaderMeta,
    fast_frames: &[&[u8]],
    full_frames: &[&[u8]],
    q0: u8,
    orig_q16: [u8; 6],
) -> Option<u64> {
    let check_hit = |k: u64| -> Option<u64> {
        if validate_key_strict(meta, fast_frames, k) && validate_key_strict(meta, full_frames, k) {
            Some(k)
        } else {
            None
        }
    };

    for idx in 0..6 {
        let mut q = orig_q16;
        for cand in 0..=255u8 {
            if cand == orig_q16[idx] {
                continue;
            }
            q[idx] = cand;
            if let Some(hit) = check_hit(key_from_q(q0, q)) {
                return Some(hit);
            }
        }
    }
    let pairs = [(0usize, 5usize), (0, 1), (1, 2), (2, 3), (3, 4), (4, 5)];
    for &(a, b) in &pairs {
        let mut q = orig_q16;
        for d in 1..=255u8 {
            q[a] = orig_q16[a] ^ d;
            q[b] = orig_q16[b] ^ d;
            if let Some(hit) = check_hit(key_from_q(q0, q)) {
                return Some(hit);
            }
        }
    }
    for d in 1..=255u8 {
        let q = [
            orig_q16[0] ^ d,
            orig_q16[1] ^ d,
            orig_q16[2] ^ d,
            orig_q16[3] ^ d,
            orig_q16[4] ^ d,
            orig_q16[5] ^ d,
        ];
        if let Some(hit) = check_hit(key_from_q(q0, q)) {
            return Some(hit);
        }
    }
    None
}

fn recover_with_mode(
    meta: &HcaHeaderMeta,
    stat_frames: &[&[u8]],
    fast_frames: &[&[u8]],
    full_frames: &[&[u8]],
    mode: u8,
) -> Option<u64> {
    let model = build_analytical_model(meta, mode);
    let scores = score_frames(&model, stat_frames);
    let mut layouts = find_ranked_layouts(stat_frames, &scores, true);
    if layouts.is_empty() {
        layouts = find_ranked_layouts(stat_frames, &scores, false);
    }
    let max_layouts = layouts.len().min(12);
    let mut saved = Vec::new();
    for (rank, &layout) in layouts.iter().take(max_layouts).enumerate() {
        let cands = solve_cycle_top_k(&scores, layout, 16);
        for &q16 in &cands {
            let k = key_from_q(layout.q0, q16);
            if validate_key_strict(meta, fast_frames, k) && validate_key_strict(meta, full_frames, k)
            {
                return Some(k);
            }
        }
        if rank < 4 {
            saved.push((layout, cands));
        }
    }
    for (layout, cands) in saved {
        for q16 in cands.into_iter().take(4) {
            if let Some(hit) = refine_grammar(meta, fast_frames, full_frames, layout.q0, q16) {
                return Some(hit);
            }
        }
    }
    None
}

/// Recovers the exact canonical low-56 effective key from sampled non-empty HCA frames, or `None`
/// if no candidate passes strict zero-tail HCA grammar validation.
pub fn recover_key_from_frames(meta: &HcaHeaderMeta, stat_frames: &[&[u8]]) -> Option<u64> {
    if stat_frames.is_empty() {
        return None;
    }
    let full_n = stat_frames.len().min(24);
    let full_frames: Vec<&[u8]> = (0..full_n)
        .map(|i| stat_frames[i * stat_frames.len() / full_n])
        .collect();
    let fast_n = full_frames.len().min(6);
    let fast_frames = &full_frames[..fast_n];

    recover_with_mode(meta, stat_frames, fast_frames, &full_frames, 0)
        .or_else(|| recover_with_mode(meta, stat_frames, fast_frames, &full_frames, 1))
}
