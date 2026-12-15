//! Default pure-Rust archive filename detector (`#![forbid(unsafe_code)]`, ~12 KiB lazy RAM).
//!
//! Evaluates candidate legacy codepages by decoding non-ASCII filename segments into Unicode
//! and computing minimum per-segment cross-entropy in **Shannon bits per raw non-ASCII byte**
//! across decoupled language models (uniform random byte baseline = 8.0 bits/byte).

use std::sync::{Arc, OnceLock};

use encoding_rs::{BIG5, EUC_KR, Encoding, GB18030, SHIFT_JIS};

use crate::{ArchiveCodepage, EncodingDetector, MAX_POOL_BYTES};

/// Default pure-Rust archive filename detector (`#![forbid(unsafe_code)]`, ~12 KiB lazy RAM).
///
/// Evaluates candidate legacy codepages by decoding non-ASCII filename segments into Unicode
/// and computing minimum per-segment cross-entropy in **Shannon bits per raw non-ASCII byte**
/// across decoupled language models (uniform random byte baseline = 8.0 bits/byte).
#[derive(Debug, Default, Clone, Copy)]
pub struct CrossEntropyDetector;

impl CrossEntropyDetector {
    pub fn arc() -> Arc<dyn EncodingDetector> {
        Arc::new(Self)
    }
}

impl EncodingDetector for CrossEntropyDetector {
    fn detect(&self, legacy_samples: &[&[u8]]) -> ArchiveCodepage {
        let segs = extract_non_ascii_segments(legacy_samples, MAX_POOL_BYTES);
        if segs.is_empty() {
            return ArchiveCodepage::Cp437;
        }
        let planes = cjk_planes();
        let raw_backslashes: usize = segs
            .iter()
            .map(|s| s.iter().filter(|&&b| b == b'\\').count())
            .sum();

        let mut best_cp = ArchiveCodepage::Cp437;
        let mut best_bits_per_byte = f32::INFINITY;

        for &cp in ArchiveCodepage::AUTO_CANDIDATES {
            let mut err_count = 0usize;
            let mut total_bits = 0.0f32;
            let mut total_na_bytes = 0usize;
            let mut decoded_backslashes = 0usize;

            for &raw_seg in &segs {
                let Some(decoded) = cp.decode_strict(raw_seg) else {
                    err_count += 1;
                    continue;
                };
                decoded_backslashes += decoded.bytes().filter(|&b| b == b'\\').count();
                let (seg_bits, coded_bytes) =
                    segment_min_cross_entropy_bits(&decoded, cp, planes);
                if coded_bytes == 0 {
                    continue;
                }
                total_bits += seg_bits;
                total_na_bytes += coded_bytes;
            }

            let score = if err_count > 0 {
                // Hard penalty for decode errors; still ordered by fewest errors as last resort.
                1000.0 + (err_count as f32) * 50.0
            } else if total_na_bytes == 0 {
                1000.0
            } else {
                let mut bpb = total_bits / (total_na_bytes as f32);
                // Cleanly absorbing raw 0x5C trail bytes (CP932/GBK/Big5 dame-moji) into valid
                // low-entropy CJK characters is a strong structural confirmation.
                if cp.is_multibyte_cjk() && raw_backslashes > decoded_backslashes && bpb < 6.5 {
                    bpb -= 0.45;
                }
                // Minimal archive-ecosystem prior (< 0.15 bits/byte) ONLY to break exact ties
                // (e.g. byte-identical pure Hiragana in GBK vs EUC-JP, or CP850 vs CP437).
                match cp {
                    ArchiveCodepage::EucJp => bpb += 0.12,
                    ArchiveCodepage::Cp437 => bpb += 0.04,
                    ArchiveCodepage::MacRoman => bpb += 0.06,
                    ArchiveCodepage::Cp1257 | ArchiveCodepage::Cp1258 => bpb += 0.15,
                    _ => {}
                }
                bpb
            };

            if score < best_bits_per_byte {
                best_bits_per_byte = score;
                best_cp = cp;
            }
        }

        best_cp
    }
}

/// Splits raw paths ONLY on `/` (NEVER `\` due to 0x5C trail bytes!), keeps segments containing
/// high bytes, strips pure-ASCII trailing extensions (`.png`/`.txt`), and stops cleanly on a
/// whole-segment boundary before `cap` bytes.
fn extract_non_ascii_segments<'a>(samples: &[&'a [u8]], cap: usize) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    let mut total = 0usize;
    for &sample in samples {
        for seg in sample.split(|&b| b == b'/') {
            if !seg.iter().any(|&b| b >= 0x80) {
                continue;
            }
            let mut trimmed = seg;
            if let Some(dot) = seg.iter().rposition(|&b| b == b'.')
                && dot > 0
                && seg[dot..].iter().all(|&b| b < 0x80)
            {
                trimmed = &seg[..dot];
            }
            if !out.is_empty() && total + 1 + trimmed.len() > cap {
                return out;
            }
            total += trimmed.len() + 1;
            out.push(trimmed);
        }
    }
    out
}

// ============================================================================
// Lazy CJK Standard Character Plane Bitsets (built from encoding_rs, ~11 KiB RAM)
// ============================================================================

const HAN_START: u32 = 0x4E00;
const HAN_LEN: usize = 0x9FFF - 0x4E00 + 1; // 20,992 chars -> 2,624 bytes
const HANGUL_START: u32 = 0xAC00;
const HANGUL_LEN: usize = 0xD7A3 - 0xAC00 + 1; // 11,172 chars -> 1,397 bytes

struct CjkPlanes {
    gb_l1: Vec<u8>,
    gb_l2: Vec<u8>,
    big5_l1: Vec<u8>,
    jis_l1: Vec<u8>,
    jis_l2: Vec<u8>,
    ksx_hangul: Vec<u8>,
    zh_top: Vec<u8>,
    zht_top: Vec<u8>,
    ja_top: Vec<u8>,
}

impl CjkPlanes {
    #[inline]
    fn set_bit(bits: &mut [u8], idx: usize) {
        bits[idx >> 3] |= 1u8 << (idx & 7);
    }

    #[inline]
    fn get_bit(bits: &[u8], idx: usize) -> bool {
        (bits[idx >> 3] & (1u8 << (idx & 7))) != 0
    }

    #[inline]
    fn han_idx(c: char) -> Option<usize> {
        (HAN_START..=0x9FFF)
            .contains(&(c as u32))
            .then(|| (c as u32 - HAN_START) as usize)
    }

    #[inline]
    fn hangul_idx(c: char) -> Option<usize> {
        (HANGUL_START..=0xD7A3)
            .contains(&(c as u32))
            .then(|| (c as u32 - HANGUL_START) as usize)
    }

    fn populate_pair_plane(
        enc: &'static Encoding,
        leads: impl IntoIterator<Item = u8>,
        trails: impl Fn(u8) -> Vec<u8>,
        index_fn: fn(char) -> Option<usize>,
        dst: &mut [u8],
    ) {
        for lead in leads {
            for trail in trails(lead) {
                if let Some(cow) =
                    enc.decode_without_bom_handling_and_without_replacement(&[lead, trail])
                {
                    let mut chars = cow.chars();
                    if let (Some(c), None) = (chars.next(), chars.next())
                        && let Some(idx) = index_fn(c)
                    {
                        Self::set_bit(dst, idx);
                    }
                }
            }
        }
    }

    fn populate_top_chars(chars_str: &str, dst: &mut [u8]) {
        for c in chars_str.chars() {
            if let Some(idx) = Self::han_idx(c) {
                Self::set_bit(dst, idx);
            }
        }
    }

    fn build() -> Self {
        let han_bytes = HAN_LEN.div_ceil(8);
        let hangul_bytes = HANGUL_LEN.div_ceil(8);
        let mut gb_l1 = vec![0u8; han_bytes];
        let mut gb_l2 = vec![0u8; han_bytes];
        let mut big5_l1 = vec![0u8; han_bytes];
        let mut jis_l1 = vec![0u8; han_bytes];
        let mut jis_l2 = vec![0u8; han_bytes];
        let mut ksx_hangul = vec![0u8; hangul_bytes];
        let mut zh_top = vec![0u8; han_bytes];
        let mut zht_top = vec![0u8; han_bytes];
        let mut ja_top = vec![0u8; han_bytes];

        // GB2312 Level 1 (0xB0A1..0xD7F9) & Level 2 (0xD8A1..0xF7FE)
        Self::populate_pair_plane(GB18030, 0xB0..=0xD7, |_| (0xA1..=0xFE).collect(), Self::han_idx, &mut gb_l1);
        Self::populate_pair_plane(GB18030, 0xD8..=0xF7, |_| (0xA1..=0xFE).collect(), Self::han_idx, &mut gb_l2);

        // Big5 Level 1 (0xA440..0xC67E)
        Self::populate_pair_plane(
            BIG5,
            0xA4..=0xC6,
            |lead| {
                let hi = if lead == 0xC6 { 0x7E } else { 0xFE };
                (0x40..=0x7E).chain(0xA1..=hi).collect()
            },
            Self::han_idx,
            &mut big5_l1,
        );

        // JIS X 0208 Level 1 (Shift-JIS 0x889F..0x9872) & Level 2 (0x989F..0x9FFC, 0xE040..0xEAA4)
        Self::populate_pair_plane(
            SHIFT_JIS,
            0x88..=0x98,
            |lead| {
                (0x40..=0x7E)
                    .chain(0x80..=0xFC)
                    .filter(|&t| !(lead == 0x88 && t < 0x9F) && !(lead == 0x98 && t > 0x72))
                    .collect()
            },
            Self::han_idx,
            &mut jis_l1,
        );
        Self::populate_pair_plane(
            SHIFT_JIS,
            (0x98..=0x9F).chain(0xE0..=0xEA),
            |lead| {
                (0x40..=0x7E)
                    .chain(0x80..=0xFC)
                    .filter(|&t| !(lead == 0x98 && t < 0x9F))
                    .collect()
            },
            Self::han_idx,
            &mut jis_l2,
        );

        // KS X 1001 common modern Hangul (EUC-KR 0xB0A1..0xC8FE, 2350 syllables)
        Self::populate_pair_plane(EUC_KR, 0xB0..=0xC8, |_| (0xA1..=0xFE).collect(), Self::hangul_idx, &mut ksx_hangul);

        Self::populate_top_chars(ZH_TOP_CHARS, &mut zh_top);
        Self::populate_top_chars(ZHT_TOP_CHARS, &mut zht_top);
        Self::populate_top_chars(JA_TOP_CHARS, &mut ja_top);

        Self {
            gb_l1,
            gb_l2,
            big5_l1,
            jis_l1,
            jis_l2,
            ksx_hangul,
            zh_top,
            zht_top,
            ja_top,
        }
    }
}

fn cjk_planes() -> &'static CjkPlanes {
    static PLANES: OnceLock<CjkPlanes> = OnceLock::new();
    PLANES.get_or_init(CjkPlanes::build)
}

// ============================================================================
// Per-Segment Cross-Entropy Evaluation (Shannon bits, lower is better!)
// Baseline reference: 1 uniform random raw byte = 8.0 bits/byte.
// ============================================================================

const NUM_LANGS: usize = 13;
const JA: usize = 0;
const ZH: usize = 1;
const ZHT: usize = 2;
const KO: usize = 3;
const RU: usize = 4;
const LW: usize = 5; // Western European Latin
const LC: usize = 6; // Central European / Baltic Latin
const TR: usize = 7; // Turkish Latin
const VI: usize = 8; // Vietnamese Latin
const EL: usize = 9; // Greek
const AR: usize = 10; // Arabic
const HE: usize = 11; // Hebrew
const TH: usize = 12; // Thai
const LATIN_LANGS: [usize; 4] = [LW, LC, TR, VI];

#[inline]
fn add_step(scores: &mut [f32; NUM_LANGS], default: f32, overrides: &[(usize, f32)]) {
    let mut step = [default; NUM_LANGS];
    for &(lang, val) in overrides {
        step[lang] = val;
    }
    for (acc, v) in scores.iter_mut().zip(step) {
        *acc += v;
    }
}

fn segment_min_cross_entropy_bits(seg: &str, cp: ArchiveCodepage, p: &CjkPlanes) -> (f32, usize) {
    let chars: Vec<char> = seg.chars().collect();

    // Language-agnostic structural chaos cost (added to every language).
    let mut chaos_bits = 0.0f32;
    let mut coded_bytes = 0usize;
    for &c in &chars {
        let o = c as u32;
        if o >= 0x80 {
            // CP932 halfwidth katakana/brackets (0xA1..0xDF) occupy 1 byte; all other CJK chars occupy 2 bytes
            // (even when the trail byte lies in ASCII 0x40..0x7E such as `表`=95 5C or `幽`=97 48!).
            coded_bytes += if cp.is_multibyte_cjk() && !(0xFF61..=0xFF9F).contains(&o) {
                2
            } else {
                1
            };
        }
        chaos_bits += match o {
            0xFFFD => 32.0,
            0x00..=0x1F if !matches!(c, '\t' | '\n' | '\r') => 24.0,
            0x7F..=0x9F => 24.0,
            0xE000..=0xF8FF => 18.0, // Private Use Area
            0x2500..=0x259F => 14.0, // Box drawing & block elements (CP437/CP866 mojibake)
            0x2100..=0x24FF if !is_common_cjk_punct(c) => 6.0,
            _ => 0.0,
        };
    }
    if coded_bytes == 0 {
        return (0.0, 0);
    }

    // Per-language Shannon negative log-likelihood accumulators (in bits).
    let mut s = [0.0f32; NUM_LANGS];
    let oos = if cp.is_multibyte_cjk() { 24.0f32 } else { 12.0f32 };

    let (mut hw_kana, mut han_cnt) = (0usize, 0usize);
    let (mut cyr_cnt, mut cyr_upper) = (0usize, 0usize);
    let (mut el_cnt, mut el_upper) = (0usize, 0usize);

    for (i, &c) in chars.iter().enumerate() {
        let o = c as u32;
        if o < 0x80 {
            continue;
        }

        if is_kana(c) {
            add_step(&mut s, oos, &[(JA, 6.6), (ZH, 16.0), (ZHT, 16.0)]);
        } else if is_halfwidth_kana(c) {
            hw_kana += 1;
            add_step(&mut s, oos, &[(JA, 10.5)]);
        } else if let Some(hidx) = CjkPlanes::han_idx(c) {
            han_cnt += 1;
            let in_gb1 = CjkPlanes::get_bit(&p.gb_l1, hidx);
            let in_gb2 = CjkPlanes::get_bit(&p.gb_l2, hidx);
            let in_b51 = CjkPlanes::get_bit(&p.big5_l1, hidx);
            let in_j1 = CjkPlanes::get_bit(&p.jis_l1, hidx);
            let in_j2 = CjkPlanes::get_bit(&p.jis_l2, hidx);

            let ja_b = if CjkPlanes::get_bit(&p.ja_top, hidx) {
                8.4
            } else if in_j1 {
                11.2
            } else if in_j2 {
                15.5
            } else {
                22.5
            };
            let zh_b = if CjkPlanes::get_bit(&p.zh_top, hidx) {
                8.2
            } else if in_gb1 && !in_b51 {
                9.2
            } else if in_gb1 {
                11.0
            } else if in_gb2 {
                15.5
            } else {
                22.5
            };
            let zht_b = if CjkPlanes::get_bit(&p.zht_top, hidx) {
                8.2
            } else if in_b51 && !in_gb1 {
                9.2
            } else if in_b51 {
                11.2
            } else {
                22.5
            };
            add_step(&mut s, oos, &[(JA, ja_b), (ZH, zh_b), (ZHT, zht_b), (KO, 17.5)]);
        } else if let Some(kidx) = CjkPlanes::hangul_idx(c) {
            let ko_b = if CjkPlanes::get_bit(&p.ksx_hangul, kidx) { 7.8 } else { 25.0 };
            add_step(&mut s, oos, &[(KO, ko_b)]);
        } else if (0x3130..=0x318F).contains(&o) {
            add_step(&mut s, oos, &[(KO, 18.0)]);
        } else if is_common_cjk_punct(c) || (0xFF01..=0xFF5E).contains(&o) {
            let pb = if matches!(c, '｢' | '｣') { 5.2 } else { 10.6 };
            add_step(&mut s, oos, &[(JA, pb), (ZH, pb), (ZHT, pb), (KO, 12.5)]);
        } else if is_cyrillic(c) {
            cyr_cnt += 1;
            cyr_upper += usize::from(c.is_uppercase());
            add_step(&mut s, oos, &[(RU, russian_unigram_bits(c))]);
        } else if is_greek(c) {
            el_cnt += 1;
            el_upper += usize::from(c.is_uppercase());
            add_step(&mut s, oos, &[(EL, greek_unigram_bits(c))]);
        } else if is_arabic(c) {
            add_step(&mut s, oos, &[(AR, if (0x0621..=0x064A).contains(&o) { 4.8 } else { 8.5 })]);
        } else if is_hebrew(c) {
            add_step(&mut s, oos, &[(HE, if (0x05D0..=0x05EA).contains(&o) { 4.8 } else { 9.5 })]);
        } else if is_thai(c) {
            add_step(&mut s, oos, &[(TH, if (0x0E01..=0x0E4E).contains(&o) { 5.0 } else { 9.5 })]);
        } else if is_latin_ext(c) {
            let is_lat = |ch: char| ch.is_ascii_alphabetic() || is_latin_ext(ch);
            let adj = (i > 0 && is_lat(chars[i - 1])) || (i + 1 < chars.len() && is_lat(chars[i + 1]));
            let ctx = if adj { 0.0f32 } else { 4.2 };

            let lw_b = if LAT_WEST.contains(c) {
                4.4 + ctx
            } else if LAT_WEST_RARE.contains(c) {
                7.6 + ctx
            } else {
                11.5
            };
            let lc_b = if LAT_CENTRAL_ONLY.contains(c) {
                let bad_polish = matches!(c, 'ń' | 'Ń')
                    && i + 1 < chars.len()
                    && matches!(chars[i + 1].to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u' | 'y');
                if bad_polish { 11.0 } else { 4.2 + ctx }
            } else if LAT_CENTRAL_SHARED.contains(c) {
                4.8 + ctx
            } else {
                11.5
            };
            let tr_b = if LAT_TURKISH_ONLY.contains(c) {
                4.0 + ctx
            } else if LAT_TURKISH_SHARED.contains(c) {
                4.8 + ctx
            } else {
                11.5
            };
            let vi_b = if is_lat_vietnamese(c) { 4.5 + ctx } else { 11.5 };
            add_step(&mut s, oos, &[(LW, lw_b), (LC, lc_b), (TR, tr_b), (VI, vi_b)]);
        } else {
            // Currency signs, superscripts, C1/Latin-1 stray punctuation
            let sym = if cp.is_multibyte_cjk() { 22.0 } else { 11.5 };
            add_step(&mut s, sym, &[]);
        }
    }

    // --- Conditional 2-gram & orthographic transition costs (in bits) ---
    for pair in chars.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let mixed_ascii = |pred: fn(char) -> bool| {
            (pred(a) && b.is_ascii_alphabetic()) || (a.is_ascii_alphabetic() && pred(b))
        };

        if is_cyrillic(a) && is_cyrillic(b) {
            s[RU] += if has_bigram(RU_BIGRAMS, lower1(a), lower1(b)) { -1.2 } else { 1.4 };
            if a.is_lowercase() && b.is_uppercase() {
                s[RU] += 5.5;
            }
        }
        if mixed_ascii(is_cyrillic) {
            s[RU] += 7.0;
        }

        if is_greek(a) && is_greek(b) {
            s[EL] += if is_greek_bigram(a, b) { -1.1 } else { 1.5 };
            if a.is_lowercase() && b.is_uppercase() {
                s[EL] += 5.5;
            }
            if a == 'ς' {
                s[EL] += 6.0;
            }
        }
        if mixed_ascii(is_greek) {
            s[EL] += 7.0;
        }

        if is_latin_ext(a) || is_latin_ext(b) {
            let mut pen = 0.0f32;
            if a.is_lowercase() && b.is_uppercase() {
                pen += 4.5;
            }
            if is_latin_ext(a) && is_latin_ext(b) && !has_bigram(LAT_ACCENT_PAIRS, lower1(a), lower1(b)) {
                pen += 3.5;
            }
            if pen > 0.0 {
                for l in LATIN_LANGS {
                    s[l] += pen;
                }
            }
        }

        if mixed_ascii(is_arabic) {
            s[AR] += 6.0;
        }
        if mixed_ascii(is_hebrew) {
            s[HE] += 6.0;
        }
        if mixed_ascii(is_thai) {
            s[TH] += 5.0;
        }
    }

    if cyr_cnt >= 3 && (cyr_upper as f32 / cyr_cnt as f32) > 0.75 {
        s[RU] += (cyr_cnt as f32) * 2.5;
    }
    if el_cnt >= 3 && (el_upper as f32 / el_cnt as f32) > 0.75 {
        s[EL] += (el_cnt as f32) * 2.5;
    }

    // Triple-window check for uppercase-letter collisions in MacRoman/CP850 mojibake
    for w in chars.windows(3) {
        if (is_latin_ext(w[0]) || is_latin_ext(w[1]) || is_latin_ext(w[2]))
            && w[0].is_uppercase()
            && w[1].is_uppercase()
            && w[2].is_lowercase()
        {
            for l in LATIN_LANGS {
                s[l] += 4.0;
            }
        }
    }

    // Halfwidth katakana mixed with Hanzi = classic GBK-as-CP932 mojibake
    if hw_kana > 0 && han_cnt > 0 {
        s[JA] += (hw_kana as f32) * 4.0;
    }

    let min_lang = s.into_iter().fold(f32::INFINITY, f32::min);
    (min_lang + chaos_bits, coded_bytes)
}

// ============================================================================
// Script Predicates & Compact Linguistic Tables
// ============================================================================

#[inline]
fn lower1(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

#[inline]
fn has_bigram(table: &str, a: char, b: char) -> bool {
    let mut buf = [0u8; 10];
    buf[0] = b'|';
    let n1 = a.encode_utf8(&mut buf[1..]).len();
    let n2 = b.encode_utf8(&mut buf[1 + n1..]).len();
    buf[1 + n1 + n2] = b'|';
    let needle = std::str::from_utf8(&buf[..2 + n1 + n2]).expect("valid UTF-8");
    table.contains(needle)
}

#[inline]
fn is_kana(c: char) -> bool {
    let o = c as u32;
    (0x3041..=0x3096).contains(&o) || (0x30A1..=0x30FA).contains(&o) || matches!(o, 0x30FC | 0x3005)
}

#[inline]
fn is_halfwidth_kana(c: char) -> bool {
    let o = c as u32;
    (0xFF66..=0xFF9F).contains(&o) || matches!(o, 0xFF61 | 0xFF64 | 0xFF65)
}

#[inline]
fn is_cyrillic(c: char) -> bool {
    (0x0400..=0x04FF).contains(&(c as u32))
}

#[inline]
fn is_greek(c: char) -> bool {
    (0x0386..=0x03CE).contains(&(c as u32))
}

#[inline]
fn is_arabic(c: char) -> bool {
    (0x0600..=0x06FF).contains(&(c as u32))
}

#[inline]
fn is_hebrew(c: char) -> bool {
    (0x0590..=0x05FF).contains(&(c as u32))
}

#[inline]
fn is_thai(c: char) -> bool {
    (0x0E00..=0x0E7F).contains(&(c as u32))
}

#[inline]
fn is_latin_ext(c: char) -> bool {
    let o = c as u32;
    ((0x00C0..=0x024F).contains(&o) || (0x1E00..=0x1EFF).contains(&o))
        && !matches!(o, 0x00D7 | 0x00F7)
}

#[inline]
fn is_common_cjk_punct(c: char) -> bool {
    ('①'..='⑩').contains(&c) || CJK_PUNCT.contains(c)
}

#[inline]
fn is_lat_vietnamese(c: char) -> bool {
    "ăĂđĐơƠưƯâÂêÊôÔ".contains(c) || (0x1EA0..=0x1EF9).contains(&(c as u32))
}

fn unigram_bits(table: &[(char, f32)], c: char) -> f32 {
    let lo = lower1(c);
    table
        .iter()
        .find_map(|&(ch, pct)| (ch == lo).then(|| -(pct / 100.0).log2()))
        .unwrap_or(10.5)
}

fn russian_unigram_bits(c: char) -> f32 {
    unigram_bits(RU_UNIGRAMS, c)
}

fn greek_unigram_bits(c: char) -> f32 {
    unigram_bits(EL_UNIGRAMS, c)
}

fn is_greek_bigram(a: char, b: char) -> bool {
    let strip = |ch: char| match lower1(ch) {
        'ά' => 'α',
        'έ' => 'ε',
        'ή' => 'η',
        'ί' | 'ϊ' | 'ΐ' => 'ι',
        'ό' => 'ο',
        'ύ' | 'ϋ' | 'ΰ' => 'υ',
        'ώ' => 'ω',
        other => other,
    };
    has_bigram(EL_BIGRAMS, strip(a), strip(b))
}

const CJK_PUNCT: &str = "\u{3000}、。，．！？（）【】「」『』《》〈〉～・ー―…－：；“”‘’＋＝％＆＠＃＄￥℃№★☆♪♫♥♡♀♂→←↑↓々〆〇ヶヵ｢｣";
const LAT_WEST: &str = "éèêëàâçùûüöäßñáíóúãõîôïÉÈÊËÀÂÇÙÛÜÖÄÑÁÍÓÚÃÕÎÔÏ";
const LAT_WEST_RARE: &str = "þðÿýæøåÞÐŸÝÆØÅ";
const LAT_CENTRAL_ONLY: &str = "ąćęłńśźżčďěňřšťůžőűāēīūķļņģėįųĄĆĘŁŃŚŹŻČĎĚŇŘŠŤŮŽŐŰĀĒĪŪĶĻŅĢĖĮŲ";
const LAT_CENTRAL_SHARED: &str = "áéíóúýÁÉÍÓÚÝ";
const LAT_TURKISH_ONLY: &str = "ğĞşŞıİ";
const LAT_TURKISH_SHARED: &str = "çÇöÖüÜ";
const LAT_ACCENT_PAIRS: &str = "|ée|és|éi|öü|äu|ść|źć|ćś|đầ|độ|";

const RU_UNIGRAMS: &[(char, f32)] = &[
    ('о', 10.97), ('е', 8.45), ('а', 8.01), ('и', 7.35), ('н', 6.70), ('т', 6.26), ('с', 5.47),
    ('р', 4.73), ('в', 4.54), ('л', 4.40), ('к', 3.49), ('м', 3.21), ('д', 2.98), ('п', 2.81),
    ('у', 2.62), ('я', 2.01), ('ы', 1.90), ('ь', 1.74), ('г', 1.70), ('з', 1.65), ('б', 1.59),
    ('ч', 1.44), ('й', 1.21), ('х', 0.97), ('ж', 0.94), ('ш', 0.73), ('ю', 0.64), ('ц', 0.48),
    ('щ', 0.36), ('э', 0.32), ('ф', 0.26), ('ё', 0.15), ('ъ', 0.04),
];

const RU_BIGRAMS: &str = "\
|ст|но|то|на|ен|ов|ни|ра|во|ко|по|ро|пр|го|ер|ос|ал|ор|не|ре|ка|та|ли|ет|ин|те|от|ло|ла|ит\
|де|ом|ан|ел|ск|до|ме|да|ак|ар|ва|ве|ви|вы|ди|ем|ес|за|из|ик|ил|им|ис|ки|ле|ма|ми|мо|мы|ны\
|об|од|ое|ок|ол|он|оп|па|пе|пи|ри|ру|са|се|си|со|су|ти|тр|ту|ть|ук|ум|ур|ус|ха|че|ши|ще|ья\
|ие|ия|ый|ой|ая|ав|аг|ад|аз|ам|ас|ат|бл|бр|вл|вн|вр|гд|гл|гр|дв|дл|дн|др|ев|ег|ед|ез|ей|ек\
|еп|ец|еч|жа|же|жи|зв|зд|зн|ив|иг|ид|иж|ир|иц|ич|кл|кн|кр|кт|ку|ль|лю|ля|мн|му|мя|нн|ну|ня\
|ож|оз|оч|пл|пу|пя|рд|рк|рм|рн|рс|рт|ря|св|сл|см|сн|сп|ср|ся|тв|тк|тн|тс|тю|тя|уг|уд|уж|уз\
|ул|ун|уп|ут|уч|це|ци|ча|чи|чн|чт|чу|ша|ше|шь|эк|эл|эт|ют|яв|ял|ян|яс|ят|ёж|ёт|чё|би|ые|жк|юб|";

const EL_UNIGRAMS: &[(char, f32)] = &[
    ('α', 10.6), ('ο', 9.1), ('ε', 8.3), ('ι', 8.1), ('τ', 7.5), ('ν', 6.6), ('σ', 5.8), ('η', 4.6),
    ('ρ', 4.1), ('π', 4.0), ('κ', 3.8), ('υ', 3.6), ('ς', 3.5), ('μ', 3.3), ('λ', 2.7), ('ω', 2.2),
    ('ά', 2.0), ('δ', 1.8), ('γ', 1.7), ('ό', 1.5), ('ί', 1.5), ('έ', 1.4), ('χ', 1.3), ('θ', 1.1),
    ('ή', 1.0), ('β', 0.8), ('φ', 0.7), ('ύ', 0.7), ('ώ', 0.5), ('ξ', 0.4), ('ζ', 0.3), ('ψ', 0.2),
];

const EL_BIGRAMS: &str = "\
|το|ου|τα|στ|αι|ει|εν|ον|αν|να|τη|ην|πο|με|κα|απ|ος|ης|ες|ις|ας|πα|αρ|ερ|ορ|πρ|κο|ια|ιο|επ\
|δι|δε|μα|νε|σε|τε|τι|ρα|ρι|ρο|λα|λε|λι|λο|μο|νο|σο|χα|χε|χο|γρ|αφ|αλ|ελ|ολ|ντ|μπ|γκ|γγ|αυ\
|ευ|οι|ων|υν|χρ|τρ|κρ|δρ|φρ|θρ|βρ|γλ|κλ|πλ|φλ|σμ|σπ|σκ|εγ|αμ|εμ|ομ|ατ|ετ|οτ|ακ|εκ|οκ|αγ|ογ\
|αδ|εδ|οδ|αχ|εχ|οχ|υπ|υτ|υρ|υς|ησ|ητ|ηρ|ηκ|ημ|ηλ|ωσ|ως|λλ|μμ|νν|ρρ|σσ|ττ|δο|γι|χη|ρχ|θη|νι\
|κη|φα|ηγ|δη|";

// Standard textbook top-frequency CJK characters (general corpora, ~400 chars each).
const ZH_TOP_CHARS: &str = "\
的一是不了人我在有他这为之大来以个中上们到说国和地也子时道出而要于就下得可你年生自会那后能对着事其里所去行过家十用发天如然作方成者多日都三小军二无同么经法当起与好看学进种将还分此心前面又定见只主没公从\
明问力理尔点文几本特做外孩相西果走月实向声车全信重机工物气每并别真打太新比才便夫再书部水像眼等体却加电界门利海受听表德少克代员许先口由死安写性马光白或住难望教命花结乐色更拉东神记处让母父应直字场平报友关放至张认接告入笑内英候民岁往何度山觉路带万男边风解叫任金快原吃妈变通师立象数四失满战远格士音轻目条呢病始达深完今提求清王化空业思切怎非找片罗钱吗语元喜曾离飞科言干流欢约各即指合反题必该论交终林请晚亲制活社祖石强\
文档件夹图视音频软件系统设置测试说明报告数据版本更新备份项目记录目录主页下载安装程序运行代码开发管理分析汇总计方案设计资料片照影乐游戏攻略补丁汉化完整免资源包工具程书籍说漫插画合集女郎男少年春夏秋冬天地山水火雷光黑白红蓝绿黄紫银玉花草树木鸟兽鱼虫猫狗兔龙凤";

const ZHT_TOP_CHARS: &str = "\
的一是不了人我在有他這為之大來以個中上們到說國和地也子時道出而要於就下得可你年生自會那後能對著事其裡所去行過家十用發天如然作方成者多日都三小軍二無同麼經法當起與好看學進種將還分此心前面又定見只主沒公從\
文檔件夾圖視音頻軟體系統設置設定測試說明報告數據資料版本更新備份專案項目紀錄記錄表目錄主頁下載安裝程式執行運行代碼開發管理分析彙總計畫計劃方案設計圖片照片影片音樂電影遊戲攻略補丁漢化完整資源工具教學書籍小說漫畫插畫合集繁體簡體檔案儲存畫面截圖修正";

const JA_TOP_CHARS: &str = "\
日一国会人年大十二本中長出三同時政事自行社見月分議後前民生連五発間対上部東者党地合市業内相方四定今回新場金員九入選立開手米力学問高代明実円関決子動京全目表戦経通外最言氏現調化当約首法性的要制治務成期取都和機平加受続進数記初指権支産点報済活原共得解交資予向際勝面告反判認参利組信在件側任引求所次昨論官増係感情投示変打直両式確果容必演歳争談能位置流格疑過局放常状球職与供役構割費付由説難優夫収断石違消神番規術備宅害配警育席訪乗残想声念助労例然限追商葉伝働形落好退頭負渡失差末守若種美命福望非観察段横深申様財港識呼達良阪候程満敗値突光路科積他処太客否師登易速存飛殺号単座破除完降責捕危給苦迎園具辞因馬愛富彼未舞亡冷適婦寄込顔類余王返妻背熱宿薬険頼覚船途許抜便留罪努精散静婚喜浮絶幸押倒等老曲払庭徒勤遅居雑招困欠更刻賛抱犯恐息遠戻願絵越欲痛笑互束似列探逃遊迷夢君閉緒折草暮酒悲晴掛到寝暗盗吸陽御歯忘雪吹娘誤洗慣礼窓昔貧怒泳祖杯疲皆鳴腹煙眠怖耳頂箱晩寒髪忙才靴恥偶偉猫幾\
小説一般巻画版書特設変履歴手続高解像度未統合公開用通常下書差分表裏前後上下左右大小新旧";
