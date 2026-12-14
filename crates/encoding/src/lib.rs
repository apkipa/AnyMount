use std::fmt;
use std::sync::{Arc, OnceLock};

use anymount_core::{VfsError, VfsErrorKind, VfsResult};
use encoding_rs::{
    BIG5, EUC_JP, EUC_KR, Encoding, GB18030, IBM866, KOI8_R, MACINTOSH, SHIFT_JIS, UTF_8,
    WINDOWS_874, WINDOWS_1250, WINDOWS_1251, WINDOWS_1252, WINDOWS_1253, WINDOWS_1254,
    WINDOWS_1255, WINDOWS_1256, WINDOWS_1257, WINDOWS_1258,
};
use oem_cp::code_table::{DECODING_TABLE_CP437, DECODING_TABLE_CP850};
use oem_cp::decode_string_complete_table;

/// Maximum pooled non-ASCII bytes fed to automatic filename encoding detection.
const MAX_POOL_BYTES: usize = 8192;

/// Archive filename codepages supported for both explicit selection and automatic detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArchiveCodepage {
    Utf8,
    /// GB18030 / GBK / GB2312 superset (Simplified Chinese & Chinese-Windows repacked CJK).
    Gbk,
    /// Windows CP932 / Shift-JIS superset (Japanese Windows).
    Cp932,
    /// Big5 / CP950 / Big5-HKSCS (Traditional Chinese).
    Big5,
    /// Windows CP949 / UHC / EUC-KR superset (Korean).
    Cp949,
    /// Unix Japanese EUC-JP.
    EucJp,
    /// Windows-1252 (Western European).
    Cp1252,
    /// Windows-1251 (Cyrillic).
    Cp1251,
    /// Windows-1250 (Central European: Polish, Czech, Hungarian, etc.).
    Cp1250,
    /// Windows-1253 (Greek).
    Cp1253,
    /// Windows-1254 (Turkish).
    Cp1254,
    /// Windows-1255 (Hebrew).
    Cp1255,
    /// Windows-1256 (Arabic).
    Cp1256,
    /// Windows-1257 (Baltic).
    Cp1257,
    /// Windows-1258 (Vietnamese).
    Cp1258,
    /// Windows-874 / TIS-620 (Thai).
    Windows874,
    /// KOI8-R (Unix Cyrillic).
    Koi8R,
    /// IBM866 / CP866 (DOS/OEM Cyrillic).
    Cp866,
    /// IBM850 / CP850 (DOS/OEM Western European).
    Cp850,
    /// IBM437 / CP437 (Original PKWARE DOS/OEM).
    Cp437,
    /// Legacy macOS MacRoman.
    MacRoman,
}

impl ArchiveCodepage {
    /// Legacy non-UTF-8 candidates evaluated during `auto` detection.
    pub const AUTO_CANDIDATES: &'static [Self] = &[
        Self::Gbk,
        Self::Cp932,
        Self::Big5,
        Self::Cp949,
        Self::EucJp,
        Self::Cp1252,
        Self::Cp1251,
        Self::Cp1250,
        Self::Cp1253,
        Self::Cp1254,
        Self::Cp1255,
        Self::Cp1256,
        Self::Cp1257,
        Self::Cp1258,
        Self::Windows874,
        Self::Koi8R,
        Self::Cp866,
        Self::Cp850,
        Self::Cp437,
        Self::MacRoman,
    ];

    pub const fn canonical_name(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Gbk => "gbk",
            Self::Cp932 => "cp932",
            Self::Big5 => "big5",
            Self::Cp949 => "cp949",
            Self::EucJp => "euc-jp",
            Self::Cp1252 => "cp1252",
            Self::Cp1251 => "cp1251",
            Self::Cp1250 => "cp1250",
            Self::Cp1253 => "cp1253",
            Self::Cp1254 => "cp1254",
            Self::Cp1255 => "cp1255",
            Self::Cp1256 => "cp1256",
            Self::Cp1257 => "cp1257",
            Self::Cp1258 => "cp1258",
            Self::Windows874 => "windows-874",
            Self::Koi8R => "koi8-r",
            Self::Cp866 => "cp866",
            Self::Cp850 => "cp850",
            Self::Cp437 => "cp437",
            Self::MacRoman => "macintosh",
        }
    }

    pub fn parse(label: &str) -> VfsResult<Self> {
        let norm: String = label
            .trim()
            .chars()
            .filter(|c| !matches!(c, '-' | '_' | ' '))
            .map(|c| c.to_ascii_lowercase())
            .collect();
        match norm.as_str() {
            "utf8" | "65001" => Ok(Self::Utf8),
            "gbk" | "gb2312" | "gb18030" | "cp936" | "936" => Ok(Self::Gbk),
            "cp932" | "932" | "shiftjis" | "sjis" | "mskanji" | "windows31j" => Ok(Self::Cp932),
            "big5" | "big5hkscs" | "cp950" | "950" => Ok(Self::Big5),
            "cp949" | "949" | "euckr" | "uhc" => Ok(Self::Cp949),
            "eucjp" => Ok(Self::EucJp),
            "cp1252" | "windows1252" | "1252" | "latin1" | "iso88591" => Ok(Self::Cp1252),
            "cp1251" | "windows1251" | "1251" => Ok(Self::Cp1251),
            "cp1250" | "windows1250" | "1250" => Ok(Self::Cp1250),
            "cp1253" | "windows1253" | "1253" | "iso88597" => Ok(Self::Cp1253),
            "cp1254" | "windows1254" | "1254" | "iso88599" => Ok(Self::Cp1254),
            "cp1255" | "windows1255" | "1255" => Ok(Self::Cp1255),
            "cp1256" | "windows1256" | "1256" => Ok(Self::Cp1256),
            "cp1257" | "windows1257" | "1257" => Ok(Self::Cp1257),
            "cp1258" | "windows1258" | "1258" => Ok(Self::Cp1258),
            "windows874" | "cp874" | "874" | "tis620" => Ok(Self::Windows874),
            "koi8r" => Ok(Self::Koi8R),
            "cp866" | "ibm866" | "866" => Ok(Self::Cp866),
            "cp850" | "ibm850" | "850" => Ok(Self::Cp850),
            "cp437" | "ibm437" | "437" => Ok(Self::Cp437),
            "macroman" | "macintosh" | "mac" => Ok(Self::MacRoman),
            _ => Err(VfsError::new(
                VfsErrorKind::InvalidPath,
                format!("unsupported archive filename encoding: '{label}'"),
            )),
        }
    }

    fn encoding_rs(self) -> Option<&'static Encoding> {
        match self {
            Self::Utf8 => Some(UTF_8),
            Self::Gbk => Some(GB18030),
            Self::Cp932 => Some(SHIFT_JIS),
            Self::Big5 => Some(BIG5),
            Self::Cp949 => Some(EUC_KR),
            Self::EucJp => Some(EUC_JP),
            Self::Cp1252 => Some(WINDOWS_1252),
            Self::Cp1251 => Some(WINDOWS_1251),
            Self::Cp1250 => Some(WINDOWS_1250),
            Self::Cp1253 => Some(WINDOWS_1253),
            Self::Cp1254 => Some(WINDOWS_1254),
            Self::Cp1255 => Some(WINDOWS_1255),
            Self::Cp1256 => Some(WINDOWS_1256),
            Self::Cp1257 => Some(WINDOWS_1257),
            Self::Cp1258 => Some(WINDOWS_1258),
            Self::Windows874 => Some(WINDOWS_874),
            Self::Koi8R => Some(KOI8_R),
            Self::Cp866 => Some(IBM866),
            Self::MacRoman => Some(MACINTOSH),
            Self::Cp850 | Self::Cp437 => None,
        }
    }

    /// Strict lossless decode: returns `None` if ANY byte sequence is invalid in this codepage.
    pub fn decode_strict(self, bytes: &[u8]) -> Option<String> {
        match self {
            Self::Utf8 => std::str::from_utf8(bytes).ok().map(str::to_string),
            Self::Cp437 => Some(decode_string_complete_table(bytes, &DECODING_TABLE_CP437)),
            Self::Cp850 => Some(decode_string_complete_table(bytes, &DECODING_TABLE_CP850)),
            _ => {
                let enc = self.encoding_rs()?;
                enc.decode_without_bom_handling_and_without_replacement(bytes)
                    .map(|cow| cow.into_owned())
            }
        }
    }

    /// Lossy fallback decode used only if a mixed-encoding archive has an unmapped entry.
    pub fn decode_lossy(self, bytes: &[u8]) -> String {
        match self {
            Self::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
            Self::Cp437 => decode_string_complete_table(bytes, &DECODING_TABLE_CP437),
            Self::Cp850 => decode_string_complete_table(bytes, &DECODING_TABLE_CP850),
            _ => {
                let enc = self.encoding_rs().expect("encoding_rs table");
                let (cow, _) = enc.decode_without_bom_handling(bytes);
                cow.into_owned()
            }
        }
    }

    /// Number of bytes per non-ASCII character (for Shannon bits-per-raw-byte normalization).
    const fn is_multibyte_cjk(self) -> bool {
        matches!(
            self,
            Self::Gbk | Self::Cp932 | Self::Big5 | Self::Cp949 | Self::EucJp
        )
    }
}

/// User-facing filename encoding policy for archive operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilenameEncoding {
    /// Protocol layer (`0x7075` + CRC32 -> Bit 11 -> strict UTF-8) followed by pluggable auto-detection.
    #[default]
    Auto,
    /// Unconditionally decode raw entry names with this codepage (overrides broken flags/headers).
    Fixed(ArchiveCodepage),
}

impl FilenameEncoding {
    pub fn parse(s: &str) -> VfsResult<Self> {
        if s.trim().eq_ignore_ascii_case("auto") {
            Ok(Self::Auto)
        } else {
            Ok(Self::Fixed(ArchiveCodepage::parse(s)?))
        }
    }
}

/// Pluggable detector for legacy non-UTF-8 archive filename pools.
pub trait EncodingDetector: Send + Sync + fmt::Debug {
    fn detect(&self, legacy_samples: &[&[u8]]) -> ArchiveCodepage;
}

/// Input descriptor for one raw archive entry filename (ZIP, RAR, or custom container).
#[derive(Debug, Clone, Copy)]
pub struct RawEntryName<'a> {
    pub raw_bytes: &'a [u8],
    pub utf8_flag: bool,
    /// Verified Info-ZIP `0x7075` Unicode Path Extra Field payload (UTF-8, CRC already checked).
    pub unicode_path_extra: Option<&'a str>,
}

/// Parses and CRC32-verifies the Info-ZIP `0x7075` Unicode Path Extra Field payload.
///
/// Format: `version: u8 (== 1) | name_crc32: u32 LE | unicode_name: UTF-8 bytes`.
pub fn parse_infozip_upath<'a>(raw_name: &[u8], extra_payload: &'a [u8]) -> Option<&'a str> {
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

/// Resolves every entry's raw filename bytes into UTF-8 BEFORE any `\` -> `/` path splitting,
/// preventing CP932/GBK/Big5 `0x5C` trail-byte ("dame-moji") corruption.
///
/// Returns `(decoded_names, detected_legacy_codepage)`.
pub fn resolve_entry_names(
    entries: &[RawEntryName<'_>],
    policy: FilenameEncoding,
    detector: &dyn EncodingDetector,
) -> VfsResult<(Vec<String>, Option<ArchiveCodepage>)> {
    match policy {
        FilenameEncoding::Fixed(cp) => {
            let mut out = Vec::with_capacity(entries.len());
            for e in entries {
                let s = if cp == ArchiveCodepage::Utf8 {
                    cp.decode_strict(e.raw_bytes).ok_or_else(|| {
                        VfsError::corrupt_archive("non-UTF-8 entry name under encoding='utf-8'")
                    })?
                } else {
                    cp.decode_strict(e.raw_bytes)
                        .unwrap_or_else(|| cp.decode_lossy(e.raw_bytes))
                };
                out.push(s);
            }
            return Ok((out, Some(cp)));
        }
        FilenameEncoding::Auto => {}
    }

    let mut resolved: Vec<Option<String>> = vec![None; entries.len()];
    let mut legacy_indices: Vec<usize> = Vec::new();
    let mut legacy_samples: Vec<&[u8]> = Vec::new();

    for (i, e) in entries.iter().enumerate() {
        // 1. Verified Info-ZIP 0x7075 Unicode Path Extra Field.
        if let Some(upath) = e.unicode_path_extra {
            resolved[i] = Some(upath.to_string());
            continue;
        }
        // 2. General Purpose Bit 11 (UTF-8 EFS flag).
        if e.utf8_flag
            && let Ok(s) = std::str::from_utf8(e.raw_bytes)
        {
            resolved[i] = Some(s.to_string());
            continue;
        }
        // 3. Pure ASCII fast-path.
        if e.raw_bytes.is_ascii() {
            // SAFETY-free: ASCII is always valid UTF-8.
            resolved[i] = Some(
                std::str::from_utf8(e.raw_bytes)
                    .expect("ASCII is valid UTF-8")
                    .to_string(),
            );
            continue;
        }
        // 4. Strict valid UTF-8 without Bit 11 (common on macOS / Unix packers).
        if let Ok(s) = std::str::from_utf8(e.raw_bytes) {
            resolved[i] = Some(s.to_string());
            continue;
        }
        // 5. Legacy non-UTF-8 entry -> pool for archive-level detection.
        legacy_indices.push(i);
        legacy_samples.push(e.raw_bytes);
    }

    let detected = if legacy_samples.is_empty() {
        None
    } else {
        let cp = detector.detect(&legacy_samples);
        for &idx in &legacy_indices {
            let raw = entries[idx].raw_bytes;
            let decoded = cp
                .decode_strict(raw)
                .unwrap_or_else(|| cp.decode_lossy(raw));
            resolved[idx] = Some(decoded);
        }
        Some(cp)
    };

    let out = resolved
        .into_iter()
        .map(|o| o.expect("all entries resolved"))
        .collect();
    Ok((out, detected))
}

// ============================================================================
// Default Pluggable Detector: Decode-Then-Score + Per-Segment Unified
// Shannon Cross-Entropy (bits per raw non-ASCII byte)
// ============================================================================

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
                // Minimal archive-ecosystem prior (< 0.12 bits/byte) ONLY to break exact ties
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
        let o = c as u32;
        if (HAN_START..=0x9FFF).contains(&o) {
            Some((o - HAN_START) as usize)
        } else {
            None
        }
    }

    #[inline]
    fn hangul_idx(c: char) -> Option<usize> {
        let o = c as u32;
        if (HANGUL_START..=0xD7A3).contains(&o) {
            Some((o - HANGUL_START) as usize)
        } else {
            None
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

        let decode_single_han = |enc: &'static Encoding, b0: u8, b1: u8, dst: &mut [u8]| {
            let pair = [b0, b1];
            if let Some(cow) = enc.decode_without_bom_handling_and_without_replacement(&pair) {
                let mut chars = cow.chars();
                if let (Some(c), None) = (chars.next(), chars.next())
                    && let Some(idx) = Self::han_idx(c)
                {
                    Self::set_bit(dst, idx);
                }
            }
        };

        // GB2312 Level 1 (0xB0A1..0xD7F9, 3755 common Simplified Hanzi) & Level 2 (0xD8A1..0xF7FE)
        for lead in 0xB0u8..=0xD7 {
            for trail in 0xA1u8..=0xFE {
                decode_single_han(GB18030, lead, trail, &mut gb_l1);
            }
        }
        for lead in 0xD8u8..=0xF7 {
            for trail in 0xA1u8..=0xFE {
                decode_single_han(GB18030, lead, trail, &mut gb_l2);
            }
        }

        // Big5 Level 1 (0xA440..0xC67E, 5401 common Traditional Hanzi)
        for lead in 0xA4u8..=0xC6 {
            for trail in (0x40u8..=0x7E).chain(0xA1u8..=0xFE) {
                if lead == 0xC6 && trail > 0x7E {
                    continue;
                }
                decode_single_han(BIG5, lead, trail, &mut big5_l1);
            }
        }

        // JIS X 0208 Level 1 Kanji (Shift-JIS 0x889F..0x9872, 2965 common Japanese Kanji)
        for lead in 0x88u8..=0x98 {
            for trail in (0x40u8..=0x7E).chain(0x80u8..=0xFC) {
                if lead == 0x88 && trail < 0x9F {
                    continue;
                }
                if lead == 0x98 && trail > 0x72 {
                    continue;
                }
                decode_single_han(SHIFT_JIS, lead, trail, &mut jis_l1);
            }
        }
        // JIS X 0208 Level 2 Kanji (Shift-JIS 0x989F..0x9FFC, 0xE040..0xEAA4)
        for lead in (0x98u8..=0x9F).chain(0xE0u8..=0xEA) {
            for trail in (0x40u8..=0x7E).chain(0x80u8..=0xFC) {
                if lead == 0x98 && trail < 0x9F {
                    continue;
                }
                decode_single_han(SHIFT_JIS, lead, trail, &mut jis_l2);
            }
        }

        // KS X 1001 common modern Hangul (EUC-KR 0xB0A1..0xC8FE, 2350 syllables = 99.9%+ real Korean)
        for lead in 0xB0u8..=0xC8 {
            for trail in 0xA1u8..=0xFE {
                let pair = [lead, trail];
                if let Some(cow) = EUC_KR.decode_without_bom_handling_and_without_replacement(&pair)
                {
                    let mut chars = cow.chars();
                    if let (Some(c), None) = (chars.next(), chars.next())
                        && let Some(idx) = Self::hangul_idx(c)
                    {
                        Self::set_bit(&mut ksx_hangul, idx);
                    }
                }
            }
        }

        for c in ZH_TOP_CHARS.chars() {
            if let Some(idx) = Self::han_idx(c) {
                Self::set_bit(&mut zh_top, idx);
            }
        }
        for c in ZHT_TOP_CHARS.chars() {
            if let Some(idx) = Self::han_idx(c) {
                Self::set_bit(&mut zht_top, idx);
            }
        }
        for c in JA_TOP_CHARS.chars() {
            if let Some(idx) = Self::han_idx(c) {
                Self::set_bit(&mut ja_top, idx);
            }
        }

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

fn segment_min_cross_entropy_bits(seg: &str, cp: ArchiveCodepage, p: &CjkPlanes) -> (f32, usize) {
    let chars: Vec<char> = seg.chars().collect();

    // Language-agnostic structural chaos cost (added to every language).
    let mut chaos_bits = 0.0f32;
    let mut coded_bytes = 0usize;
    for &c in &chars {
        let o = c as u32;
        if o >= 0x80 {
            // Exact byte width consumed by this non-ASCII character in `cp`:
            // CP932 halfwidth katakana/brackets (0xA1..0xDF) occupy 1 byte; all other CJK chars occupy 2 bytes
            // (even when the trail byte lies in ASCII 0x40..0x7E such as `表`=95 5C or `幽`=97 48!).
            let char_bytes = if cp.is_multibyte_cjk() && !(0xFF61..=0xFF9F).contains(&o) {
                2
            } else {
                1
            };
            coded_bytes += char_bytes;
        }
        if o == 0xFFFD {
            chaos_bits += 32.0;
        } else if (o < 0x20 && !matches!(c, '\t' | '\n' | '\r')) || (0x7F..=0x9F).contains(&o) {
            chaos_bits += 24.0;
        } else if (0xE000..=0xF8FF).contains(&o) {
            // Private Use Area
            chaos_bits += 18.0;
        } else if (0x2500..=0x259F).contains(&o) {
            // Box drawing & block elements (classic CP437/CP866 mojibake)
            chaos_bits += 14.0;
        } else if (0x2100..=0x24FF).contains(&o) && !is_common_cjk_punct(c) {
            chaos_bits += 6.0;
        }
    }
    if coded_bytes == 0 {
        return (0.0, 0);
    }

    // Per-language Shannon negative log-likelihood accumulators (in bits).
    // For 2-byte CJK encodings, a real character (~7..12 bits) divides by 2 raw bytes -> 3.5..6.0 bits/byte.
    // For 1-byte encodings, a real character (~3.5..5.5 bits) divides by 1 raw byte -> 3.5..5.5 bits/byte.
    // Out-of-language / rare / mojibake characters cost ~10..18 bits per char (>> 8.0 bits/byte!).
    let mut ja = 0.0f32;
    let mut zh = 0.0f32;
    let mut zht = 0.0f32;
    let mut ko = 0.0f32;
    let mut ru = 0.0f32;
    let mut lw = 0.0f32; // Western European Latin
    let mut lc = 0.0f32; // Central European / Baltic Latin
    let mut tr = 0.0f32; // Turkish Latin
    let mut vi = 0.0f32; // Vietnamese Latin
    let mut el = 0.0f32; // Greek
    let mut ar = 0.0f32; // Arabic
    let mut he = 0.0f32; // Hebrew
    let mut th = 0.0f32; // Thai

    // Out-of-script cost scales naturally with byte width (12 bits/byte = well above random 8.0).
    let oos = if cp.is_multibyte_cjk() { 24.0f32 } else { 12.0f32 };

    let mut hw_kana = 0usize;
    let mut han_cnt = 0usize;
    let mut cyr_cnt = 0usize;
    let mut cyr_upper = 0usize;
    let mut el_cnt = 0usize;
    let mut el_upper = 0usize;

    for (i, &c) in chars.iter().enumerate() {
        let o = c as u32;
        if o < 0x80 {
            continue;
        }

        if is_kana(c) {
            // ~170 kana symbols -> log2(170) ~= 7.4 bits for 2 bytes (= 3.7 bits/byte)
            ja += 6.6;
            zh += 16.0;
            zht += 16.0;
            ko += oos;
            ru += oos;
            lw += oos;
            lc += oos;
            tr += oos;
            vi += oos;
            el += oos;
            ar += oos;
            he += oos;
            th += oos;
        } else if is_halfwidth_kana(c) {
            hw_kana += 1;
            // Halfwidth katakana is 1 byte in CP932; rare in filenames and frequently generated by GBK->CP932 mojibake.
            ja += 10.5;
            zh += oos;
            zht += oos;
            ko += oos;
            ru += oos;
            lw += oos;
            lc += oos;
            tr += oos;
            vi += oos;
            el += oos;
            ar += oos;
            he += oos;
            th += oos;
        } else if let Some(hidx) = CjkPlanes::han_idx(c) {
            han_cnt += 1;
            let in_gb1 = CjkPlanes::get_bit(&p.gb_l1, hidx);
            let in_gb2 = CjkPlanes::get_bit(&p.gb_l2, hidx);
            let in_b51 = CjkPlanes::get_bit(&p.big5_l1, hidx);
            let in_j1 = CjkPlanes::get_bit(&p.jis_l1, hidx);
            let in_j2 = CjkPlanes::get_bit(&p.jis_l2, hidx);

            // Japanese Kanji self-information (~8.5 bits top Joyo, ~11.2 L1, ~15.5 L2, ~22.5 rare)
            ja += if CjkPlanes::get_bit(&p.ja_top, hidx) {
                8.4
            } else if in_j1 {
                11.2
            } else if in_j2 {
                15.5
            } else {
                22.5
            };

            // Simplified Chinese self-information
            zh += if CjkPlanes::get_bit(&p.zh_top, hidx) {
                8.2
            } else if in_gb1 && !in_b51 {
                // Distinctively Simplified L1 Hanzi
                9.2
            } else if in_gb1 {
                11.0
            } else if in_gb2 {
                15.5
            } else {
                22.5
            };

            // Traditional Chinese self-information
            zht += if CjkPlanes::get_bit(&p.zht_top, hidx) {
                8.2
            } else if in_b51 && !in_gb1 {
                // Distinctively Traditional L1 Hanzi
                9.2
            } else if in_b51 {
                11.2
            } else {
                22.5
            };

            ko += 17.5; // Hanja is rare in modern Korean filenames
            ru += oos;
            lw += oos;
            lc += oos;
            tr += oos;
            vi += oos;
            el += oos;
            ar += oos;
            he += oos;
            th += oos;
        } else if let Some(kidx) = CjkPlanes::hangul_idx(c) {
            // KS X 1001 2350 modern Hangul syllables (~7.8 bits / 2B = 3.9 bits/B)
            // vs UHC 8822 archaic dead Hangul syllables (~25 bits / 2B = 12.5 bits/B -> kills Shift-JIS-as-CP949!).
            ko += if CjkPlanes::get_bit(&p.ksx_hangul, kidx) {
                7.8
            } else {
                25.0
            };
            ja += oos;
            zh += oos;
            zht += oos;
            ru += oos;
            lw += oos;
            lc += oos;
            tr += oos;
            vi += oos;
            el += oos;
            ar += oos;
            he += oos;
            th += oos;
        } else if (0x3130..=0x318F).contains(&o) {
            // Compatibility Hangul Jamo (uncommon standalone in filenames)
            ko += 18.0;
            ja += oos;
            zh += oos;
            zht += oos;
            ru += oos;
            lw += oos;
            lc += oos;
            tr += oos;
            vi += oos;
            el += oos;
            ar += oos;
            he += oos;
            th += oos;
        } else if is_common_cjk_punct(c) || (0xFF01..=0xFF5E).contains(&o) {
            // Halfwidth Japanese corner brackets `｢` `｣` are 1 byte in CP932; other CJK punct is 2 bytes.
            let punct_bits = if matches!(c, '｢' | '｣') { 5.2 } else { 10.6 };
            ja += punct_bits;
            zh += punct_bits;
            zht += punct_bits;
            ko += 12.5;
            ru += oos;
            lw += oos;
            lc += oos;
            tr += oos;
            vi += oos;
            el += oos;
            ar += oos;
            he += oos;
            th += oos;
        } else if is_cyrillic(c) {
            cyr_cnt += 1;
            if c.is_uppercase() {
                cyr_upper += 1;
            }
            ru += russian_unigram_bits(c);
            ja += oos;
            zh += oos;
            zht += oos;
            ko += oos;
            lw += oos;
            lc += oos;
            tr += oos;
            vi += oos;
            el += oos;
            ar += oos;
            he += oos;
            th += oos;
        } else if is_greek(c) {
            el_cnt += 1;
            if c.is_uppercase() {
                el_upper += 1;
            }
            el += greek_unigram_bits(c);
            ja += oos;
            zh += oos;
            zht += oos;
            ko += oos;
            ru += oos;
            lw += oos;
            lc += oos;
            tr += oos;
            vi += oos;
            ar += oos;
            he += oos;
            th += oos;
        } else if is_arabic(c) {
            ar += if (0x0621..=0x064A).contains(&o) {
                4.8
            } else {
                8.5
            };
            ja += oos;
            zh += oos;
            zht += oos;
            ko += oos;
            ru += oos;
            lw += oos;
            lc += oos;
            tr += oos;
            vi += oos;
            el += oos;
            he += oos;
            th += oos;
        } else if is_hebrew(c) {
            he += if (0x05D0..=0x05EA).contains(&o) {
                4.8
            } else {
                9.5
            };
            ja += oos;
            zh += oos;
            zht += oos;
            ko += oos;
            ru += oos;
            lw += oos;
            lc += oos;
            tr += oos;
            vi += oos;
            el += oos;
            ar += oos;
            th += oos;
        } else if is_thai(c) {
            th += if (0x0E01..=0x0E4E).contains(&o) {
                5.0
            } else {
                9.5
            };
            ja += oos;
            zh += oos;
            zht += oos;
            ko += oos;
            ru += oos;
            lw += oos;
            lc += oos;
            tr += oos;
            vi += oos;
            el += oos;
            ar += oos;
            he += oos;
        } else if is_latin_ext(c) {
            // Context: real European accented letters appear inside Latin words (adjacent to Latin/ASCII letters).
            let prev_lat = i > 0 && (chars[i - 1].is_ascii_alphabetic() || is_latin_ext(chars[i - 1]));
            let next_lat =
                i + 1 < chars.len() && (chars[i + 1].is_ascii_alphabetic() || is_latin_ext(chars[i + 1]));
            let ctx_delta = if prev_lat || next_lat { 0.0f32 } else { 4.2 };

            lw += if is_lat_west(c) {
                4.4 + ctx_delta
            } else if is_lat_west_rare(c) {
                7.6 + ctx_delta
            } else {
                11.5
            };

            lc += if is_lat_central_only(c) {
                // Polish 'ń' cannot precede a vowel (Polish orthography uses 'ni+vowel').
                let bad_polish = matches!(c, 'ń' | 'Ń')
                    && i + 1 < chars.len()
                    && matches!(
                        chars[i + 1].to_ascii_lowercase(),
                        'a' | 'e' | 'i' | 'o' | 'u' | 'y'
                    );
                if bad_polish {
                    11.0
                } else {
                    4.2 + ctx_delta
                }
            } else if is_lat_central(c) {
                4.8 + ctx_delta
            } else {
                11.5
            };

            tr += if is_lat_turkish_only(c) {
                4.0 + ctx_delta
            } else if is_lat_turkish(c) {
                4.8 + ctx_delta
            } else {
                11.5
            };

            vi += if is_lat_vietnamese(c) {
                4.5 + ctx_delta
            } else {
                11.5
            };

            ja += oos;
            zh += oos;
            zht += oos;
            ko += oos;
            ru += oos;
            el += oos;
            ar += oos;
            he += oos;
            th += oos;
        } else {
            // Currency signs, superscripts, C1/Latin-1 stray punctuation (¤¥§£±²³¶µªº‚„†‡‰‹›)
            let sym = if cp.is_multibyte_cjk() { 22.0 } else { 11.5 };
            ja += sym;
            zh += sym;
            zht += sym;
            ko += sym;
            ru += sym;
            lw += sym;
            lc += sym;
            tr += sym;
            vi += sym;
            el += sym;
            ar += sym;
            he += sym;
            th += sym;
        }
    }

    // --- Conditional 2-gram & orthographic transition costs (in bits) ---
    // 1. Russian Cyrillic 2-gram conditional entropy & case/script coherence
    for pair in chars.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if is_cyrillic(a) && is_cyrillic(b) {
            if is_russian_bigram(a, b) {
                ru -= 1.2; // Conditional entropy reduction from predictable Russian bigram
            } else {
                ru += 1.4; // Surprising Cyrillic transition
            }
            if a.is_lowercase() && b.is_uppercase() {
                ru += 5.5; // Classic KOI8-R <-> CP1251 case inversion giveaway
            }
        }
        if (is_cyrillic(a) && b.is_ascii_alphabetic())
            || (a.is_ascii_alphabetic() && is_cyrillic(b))
        {
            ru += 7.0; // Intra-word Cyrillic+ASCII mixing (e.g. CP866 mojibake "ЧHБXОqЧl")
        }
    }
    if cyr_cnt >= 3 && (cyr_upper as f32 / cyr_cnt as f32) > 0.75 {
        ru += (cyr_cnt as f32) * 2.5; // KOI8-R decoded as CP1251 turns lowercase words ALL-CAPS
    }

    // 2. Greek 2-gram conditional entropy & orthographic coherence
    for pair in chars.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if is_greek(a) && is_greek(b) {
            if is_greek_bigram(a, b) {
                el -= 1.1;
            } else {
                el += 1.5;
            }
            if a.is_lowercase() && b.is_uppercase() {
                el += 5.5;
            }
            if a == 'ς' {
                el += 6.0; // Final sigma mid-word is orthographically illegal
            }
        }
        if (is_greek(a) && b.is_ascii_alphabetic()) || (a.is_ascii_alphabetic() && is_greek(b)) {
            el += 7.0;
        }
    }
    if el_cnt >= 3 && (el_upper as f32 / el_cnt as f32) > 0.75 {
        el += (el_cnt as f32) * 2.5;
    }

    // 3. Latin diacritic case-jump & consecutive-accent anomaly
    for pair in chars.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if is_latin_ext(a) || is_latin_ext(b) {
            if a.is_lowercase() && b.is_uppercase() {
                lw += 4.5;
                lc += 4.5;
                tr += 4.5;
                vi += 4.5;
            }
            if is_latin_ext(a) && is_latin_ext(b) && !is_plausible_latin_accent_pair(a, b) {
                lw += 3.5;
                lc += 3.5;
                tr += 3.5;
                vi += 3.5;
            }
        }
    }
    // Triple-window check for uppercase-letter collisions like "ÅXé" or "HÅX" in MacRoman/CP850 mojibake
    for w in chars.windows(3) {
        if (is_latin_ext(w[0]) || is_latin_ext(w[1]) || is_latin_ext(w[2]))
            && w[0].is_uppercase()
            && w[1].is_uppercase()
            && w[2].is_lowercase()
        {
            lw += 4.0;
            lc += 4.0;
            tr += 4.0;
            vi += 4.0;
        }
    }

    // 4. Arabic / Hebrew / Thai intra-word ASCII mixing penalty
    for pair in chars.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if (is_arabic(a) && b.is_ascii_alphabetic()) || (a.is_ascii_alphabetic() && is_arabic(b)) {
            ar += 6.0;
        }
        if (is_hebrew(a) && b.is_ascii_alphabetic()) || (a.is_ascii_alphabetic() && is_hebrew(b)) {
            he += 6.0;
        }
        if (is_thai(a) && b.is_ascii_alphabetic()) || (a.is_ascii_alphabetic() && is_thai(b)) {
            th += 5.0;
        }
    }

    // 5. Halfwidth katakana mixed with Hanzi = classic GBK-as-CP932 mojibake
    if hw_kana > 0 && han_cnt > 0 {
        ja += (hw_kana as f32) * 4.0;
    }

    let min_lang = [ja, zh, zht, ko, ru, lw, lc, tr, vi, el, ar, he, th]
        .into_iter()
        .fold(f32::INFINITY, f32::min);
    (min_lang + chaos_bits, coded_bytes)
}

// ============================================================================
// Standard Script Predicates & Linguistic Frequency Tables
// ============================================================================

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
    matches!(
        c,
        '\u{3000}'
            | '、'
            | '。'
            | '，'
            | '．'
            | '！'
            | '？'
            | '（'
            | '）'
            | '【'
            | '】'
            | '「'
            | '」'
            | '『'
            | '』'
            | '《'
            | '》'
            | '〈'
            | '〉'
            | '～'
            | '・'
            | 'ー'
            | '―'
            | '…'
            | '－'
            | '：'
            | '；'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '＋'
            | '＝'
            | '％'
            | '＆'
            | '＠'
            | '＃'
            | '＄'
            | '￥'
            | '℃'
            | '№'
            | '★'
            | '☆'
            | '♪'
            | '♫'
            | '♥'
            | '♡'
            | '♀'
            | '♂'
            | '→'
            | '←'
            | '↑'
            | '↓'
            | '①'..='⑩'
            | '々'
            | '〆'
            | '〇'
            | 'ヶ'
            | 'ヵ'
            | '｢'
            | '｣'
    )
}

#[inline]
fn is_lat_west(c: char) -> bool {
    matches!(
        c,
        'é' | 'è'
            | 'ê'
            | 'ë'
            | 'à'
            | 'â'
            | 'ç'
            | 'ù'
            | 'û'
            | 'ü'
            | 'ö'
            | 'ä'
            | 'ß'
            | 'ñ'
            | 'á'
            | 'í'
            | 'ó'
            | 'ú'
            | 'ã'
            | 'õ'
            | 'î'
            | 'ô'
            | 'ï'
            | 'É'
            | 'È'
            | 'Ê'
            | 'Ë'
            | 'À'
            | 'Â'
            | 'Ç'
            | 'Ù'
            | 'Û'
            | 'Ü'
            | 'Ö'
            | 'Ä'
            | 'Ñ'
            | 'Á'
            | 'Í'
            | 'Ó'
            | 'Ú'
            | 'Ã'
            | 'Õ'
            | 'Î'
            | 'Ô'
            | 'Ï'
    )
}

#[inline]
fn is_lat_west_rare(c: char) -> bool {
    matches!(
        c,
        'þ' | 'ð' | 'ÿ' | 'ý' | 'æ' | 'ø' | 'å' | 'Þ' | 'Ð' | 'Ÿ' | 'Ý' | 'Æ' | 'Ø' | 'Å'
    )
}

#[inline]
fn is_lat_central_only(c: char) -> bool {
    matches!(
        c,
        'ą' | 'ć'
            | 'ę'
            | 'ł'
            | 'ń'
            | 'ś'
            | 'ź'
            | 'ż'
            | 'č'
            | 'ď'
            | 'ě'
            | 'ň'
            | 'ř'
            | 'š'
            | 'ť'
            | 'ů'
            | 'ž'
            | 'ő'
            | 'ű'
            | 'ā'
            | 'ē'
            | 'ī'
            | 'ū'
            | 'ķ'
            | 'ļ'
            | 'ņ'
            | 'ģ'
            | 'ė'
            | 'į'
            | 'ų'
            | 'Ą'
            | 'Ć'
            | 'Ę'
            | 'Ł'
            | 'Ń'
            | 'Ś'
            | 'Ź'
            | 'Ż'
            | 'Č'
            | 'Ď'
            | 'Ě'
            | 'Ň'
            | 'Ř'
            | 'Š'
            | 'Ť'
            | 'Ů'
            | 'Ž'
            | 'Ő'
            | 'Ű'
            | 'Ā'
            | 'Ē'
            | 'Ī'
            | 'Ū'
            | 'Ķ'
            | 'Ļ'
            | 'Ņ'
            | 'Ģ'
            | 'Ė'
            | 'Į'
            | 'Ų'
    )
}

#[inline]
fn is_lat_central(c: char) -> bool {
    is_lat_central_only(c) || matches!(c, 'á' | 'é' | 'í' | 'ó' | 'ú' | 'ý' | 'Á' | 'É' | 'Í' | 'Ó' | 'Ú' | 'Ý')
}

#[inline]
fn is_lat_turkish_only(c: char) -> bool {
    matches!(c, 'ğ' | 'Ğ' | 'ş' | 'Ş' | 'ı' | 'İ')
}

#[inline]
fn is_lat_turkish(c: char) -> bool {
    is_lat_turkish_only(c) || matches!(c, 'ç' | 'Ç' | 'ö' | 'Ö' | 'ü' | 'Ü')
}

#[inline]
fn is_lat_vietnamese(c: char) -> bool {
    matches!(
        c,
        'ă' | 'Ă' | 'đ' | 'Đ' | 'ơ' | 'Ơ' | 'ư' | 'Ư' | 'â' | 'Â' | 'ê' | 'Ê' | 'ô' | 'Ô'
    ) || (0x1EA0..=0x1EF9).contains(&(c as u32))
}

#[inline]
fn is_plausible_latin_accent_pair(a: char, b: char) -> bool {
    let al = a.to_lowercase().next().unwrap_or(a);
    let bl = b.to_lowercase().next().unwrap_or(b);
    matches!(
        (al, bl),
        ('é', 'e')
            | ('é', 's')
            | ('é', 'i')
            | ('ö', 'ü')
            | ('ä', 'u')
            | ('ś', 'ć')
            | ('ź', 'ć')
            | ('ć', 'ś')
            | ('đ', 'ầ')
            | ('đ', 'ộ')
    )
}

/// Standard Russian letter self-information `-log2(p)` in bits (33-letter modern Cyrillic).
fn russian_unigram_bits(c: char) -> f32 {
    let lo = c.to_lowercase().next().unwrap_or(c);
    let freq_pct: f32 = match lo {
        'о' => 10.97,
        'е' => 8.45,
        'а' => 8.01,
        'и' => 7.35,
        'н' => 6.70,
        'т' => 6.26,
        'с' => 5.47,
        'р' => 4.73,
        'в' => 4.54,
        'л' => 4.40,
        'к' => 3.49,
        'м' => 3.21,
        'д' => 2.98,
        'п' => 2.81,
        'у' => 2.62,
        'я' => 2.01,
        'ы' => 1.90,
        'ь' => 1.74,
        'г' => 1.70,
        'з' => 1.65,
        'б' => 1.59,
        'ч' => 1.44,
        'й' => 1.21,
        'х' => 0.97,
        'ж' => 0.94,
        'ш' => 0.73,
        'ю' => 0.64,
        'ц' => 0.48,
        'щ' => 0.36,
        'э' => 0.32,
        'ф' => 0.26,
        'ё' => 0.15,
        'ъ' => 0.04,
        _ => return 10.5, // Non-Russian Cyrillic (unusual in random mojibake)
    };
    -(freq_pct / 100.0).log2()
}

fn is_russian_bigram(a: char, b: char) -> bool {
    let al = a.to_lowercase().next().unwrap_or(a);
    let bl = b.to_lowercase().next().unwrap_or(b);
    matches!(
        (al, bl),
        ('с', 'т') | ('н', 'о') | ('т', 'о') | ('н', 'а') | ('е', 'н') | ('о', 'в')
        | ('н', 'и') | ('р', 'а') | ('в', 'о') | ('к', 'о') | ('п', 'о') | ('р', 'о')
        | ('п', 'р') | ('г', 'о') | ('е', 'р') | ('о', 'с') | ('а', 'л') | ('о', 'р')
        | ('н', 'е') | ('р', 'е') | ('к', 'а') | ('т', 'а') | ('л', 'и') | ('е', 'т')
        | ('и', 'н') | ('т', 'е') | ('о', 'т') | ('л', 'о') | ('л', 'а') | ('и', 'т')
        | ('д', 'е') | ('о', 'м') | ('а', 'н') | ('е', 'л') | ('с', 'к') | ('д', 'о')
        | ('м', 'е') | ('д', 'а') | ('а', 'к') | ('а', 'р') | ('в', 'а') | ('в', 'е')
        | ('в', 'и') | ('в', 'ы') | ('д', 'и') | ('е', 'м') | ('е', 'с') | ('з', 'а')
        | ('и', 'з') | ('и', 'к') | ('и', 'л') | ('и', 'м') | ('и', 'с') | ('к', 'и')
        | ('л', 'е') | ('м', 'а') | ('м', 'и') | ('м', 'о') | ('м', 'ы') | ('н', 'ы')
        | ('о', 'б') | ('о', 'д') | ('о', 'е') | ('о', 'к') | ('о', 'л') | ('о', 'н')
        | ('о', 'п') | ('п', 'а') | ('п', 'е') | ('п', 'и') | ('р', 'и') | ('р', 'у')
        | ('с', 'а') | ('с', 'е') | ('с', 'и') | ('с', 'о') | ('с', 'у') | ('т', 'и')
        | ('т', 'р') | ('т', 'у') | ('т', 'ь') | ('у', 'к') | ('у', 'м') | ('у', 'р')
        | ('у', 'с') | ('х', 'а') | ('ч', 'е') | ('ш', 'и') | ('щ', 'е') | ('ь', 'я')
        | ('и', 'е') | ('и', 'я') | ('ы', 'й') | ('о', 'й') | ('а', 'я') | ('а', 'в')
        | ('а', 'г') | ('а', 'д') | ('а', 'з') | ('а', 'м') | ('а', 'с') | ('а', 'т')
        | ('б', 'л') | ('б', 'р') | ('в', 'л') | ('в', 'н') | ('в', 'р') | ('г', 'д')
        | ('г', 'л') | ('г', 'р') | ('д', 'в') | ('д', 'л') | ('д', 'н') | ('д', 'р')
        | ('е', 'в') | ('е', 'г') | ('е', 'д') | ('е', 'з') | ('е', 'й') | ('е', 'к')
        | ('е', 'п') | ('е', 'ц') | ('е', 'ч') | ('ж', 'а') | ('ж', 'е') | ('ж', 'и')
        | ('з', 'в') | ('з', 'д') | ('з', 'н') | ('и', 'в') | ('и', 'г') | ('и', 'д')
        | ('и', 'ж') | ('и', 'р') | ('и', 'ц') | ('и', 'ч') | ('к', 'л') | ('к', 'н')
        | ('к', 'р') | ('к', 'т') | ('к', 'у') | ('л', 'ь') | ('л', 'ю') | ('л', 'я')
        | ('м', 'н') | ('м', 'у') | ('м', 'я') | ('н', 'н') | ('н', 'у') | ('н', 'я')
        | ('о', 'ж') | ('о', 'з') | ('о', 'ч') | ('п', 'л') | ('п', 'у') | ('п', 'я')
        | ('р', 'д') | ('р', 'к') | ('р', 'м') | ('р', 'н') | ('р', 'с') | ('р', 'т')
        | ('р', 'я') | ('с', 'в') | ('с', 'л') | ('с', 'м') | ('с', 'н') | ('с', 'п')
        | ('с', 'р') | ('с', 'я') | ('т', 'в') | ('т', 'к') | ('т', 'н') | ('т', 'с')
        | ('т', 'ю') | ('т', 'я') | ('у', 'г') | ('у', 'д') | ('у', 'ж') | ('у', 'з')
        | ('у', 'л') | ('у', 'н') | ('у', 'п') | ('у', 'т') | ('у', 'ч') | ('ц', 'е')
        | ('ц', 'и') | ('ч', 'а') | ('ч', 'и') | ('ч', 'н') | ('ч', 'т') | ('ч', 'у')
        | ('ш', 'а') | ('ш', 'е') | ('ш', 'ь') | ('э', 'к') | ('э', 'л') | ('э', 'т')
        | ('ю', 'т') | ('я', 'в') | ('я', 'л') | ('я', 'н') | ('я', 'с') | ('я', 'т')
        | ('ё', 'ж') | ('ё', 'т') | ('ч', 'ё') | ('б', 'и') | ('ы', 'е') | ('ж', 'к')
        | ('ю', 'б')
    )
}

/// Standard Modern Greek letter self-information `-log2(p)` in bits.
fn greek_unigram_bits(c: char) -> f32 {
    let lo = c.to_lowercase().next().unwrap_or(c);
    let freq_pct: f32 = match lo {
        'α' => 10.6,
        'ο' => 9.1,
        'ε' => 8.3,
        'ι' => 8.1,
        'τ' => 7.5,
        'ν' => 6.6,
        'σ' => 5.8,
        'η' => 4.6,
        'ρ' => 4.1,
        'π' => 4.0,
        'κ' => 3.8,
        'υ' => 3.6,
        'ς' => 3.5,
        'μ' => 3.3,
        'λ' => 2.7,
        'ω' => 2.2,
        'ά' => 2.0,
        'δ' => 1.8,
        'γ' => 1.7,
        'ό' | 'ί' => 1.5,
        'έ' => 1.4,
        'χ' => 1.3,
        'θ' => 1.1,
        'ή' => 1.0,
        'β' => 0.8,
        'φ' | 'ύ' => 0.7,
        'ώ' => 0.5,
        'ξ' => 0.4,
        'ζ' => 0.3,
        'ψ' => 0.2,
        _ => return 10.5,
    };
    -(freq_pct / 100.0).log2()
}

fn is_greek_bigram(a: char, b: char) -> bool {
    let strip_accent = |ch: char| -> char {
        match ch.to_lowercase().next().unwrap_or(ch) {
            'ά' => 'α',
            'έ' => 'ε',
            'ή' => 'η',
            'ί' | 'ϊ' | 'ΐ' => 'ι',
            'ό' => 'ο',
            'ύ' | 'ϋ' | 'ΰ' => 'υ',
            'ώ' => 'ω',
            other => other,
        }
    };
    let al = strip_accent(a);
    let bl = strip_accent(b);
    matches!(
        (al, bl),
        ('τ', 'ο') | ('ο', 'υ') | ('τ', 'α') | ('σ', 'τ') | ('α', 'ι') | ('ε', 'ι')
        | ('ε', 'ν') | ('ο', 'ν') | ('α', 'ν') | ('ν', 'α') | ('τ', 'η') | ('η', 'ν')
        | ('π', 'ο') | ('μ', 'ε') | ('κ', 'α') | ('α', 'π') | ('ο', 'ς') | ('η', 'ς')
        | ('ε', 'ς') | ('ι', 'ς') | ('α', 'ς') | ('π', 'α') | ('α', 'ρ') | ('ε', 'ρ')
        | ('ο', 'ρ') | ('π', 'ρ') | ('κ', 'ο') | ('ι', 'α') | ('ι', 'ο') | ('ε', 'π')
        | ('δ', 'ι') | ('δ', 'ε') | ('μ', 'α') | ('ν', 'ε') | ('σ', 'ε') | ('τ', 'ε')
        | ('τ', 'ι') | ('ρ', 'α') | ('ρ', 'ι') | ('ρ', 'ο') | ('λ', 'α') | ('λ', 'ε')
        | ('λ', 'ι') | ('λ', 'ο') | ('μ', 'ο') | ('ν', 'ο') | ('σ', 'ο') | ('χ', 'α')
        | ('χ', 'ε') | ('χ', 'ο') | ('γ', 'ρ') | ('α', 'φ') | ('α', 'λ') | ('ε', 'λ')
        | ('ο', 'λ') | ('ν', 'τ') | ('μ', 'π') | ('γ', 'κ') | ('γ', 'γ') | ('α', 'υ')
        | ('ε', 'υ') | ('ο', 'ι') | ('ω', 'ν') | ('υ', 'ν') | ('χ', 'ρ') | ('τ', 'ρ')
        | ('κ', 'ρ') | ('δ', 'ρ') | ('φ', 'ρ') | ('θ', 'ρ') | ('β', 'ρ') | ('γ', 'λ')
        | ('κ', 'λ') | ('π', 'λ') | ('φ', 'λ') | ('σ', 'μ') | ('σ', 'π') | ('σ', 'κ')
        | ('ε', 'γ') | ('α', 'μ') | ('ε', 'μ') | ('ο', 'μ') | ('α', 'τ') | ('ε', 'τ')
        | ('ο', 'τ') | ('α', 'κ') | ('ε', 'κ') | ('ο', 'κ') | ('α', 'γ') | ('ο', 'γ')
        | ('α', 'δ') | ('ε', 'δ') | ('ο', 'δ') | ('α', 'χ') | ('ε', 'χ') | ('ο', 'χ')
        | ('υ', 'π') | ('υ', 'τ') | ('υ', 'ρ') | ('υ', 'ς') | ('η', 'σ') | ('η', 'τ')
        | ('η', 'ρ') | ('η', 'κ') | ('η', 'μ') | ('η', 'λ') | ('ω', 'σ') | ('ω', 'ς')
        | ('λ', 'λ') | ('μ', 'μ') | ('ν', 'ν') | ('ρ', 'ρ') | ('σ', 'σ') | ('τ', 'τ')
        | ('δ', 'ο') | ('γ', 'ι') | ('χ', 'η') | ('ρ', 'χ') | ('θ', 'η') | ('ν', 'ι')
        | ('κ', 'η') | ('φ', 'α') | ('η', 'γ') | ('δ', 'η')
    )
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_with(cp: ArchiveCodepage, s: &str) -> Vec<u8> {
        match cp {
            ArchiveCodepage::Utf8 => s.as_bytes().to_vec(),
            ArchiveCodepage::Cp437 => {
                oem_cp::encode_string_checked(s, &oem_cp::code_table::ENCODING_TABLE_CP437)
                    .unwrap_or_else(|| panic!("test string not representable in CP437: {s}"))
            }
            ArchiveCodepage::Cp850 => {
                oem_cp::encode_string_checked(s, &oem_cp::code_table::ENCODING_TABLE_CP850)
                    .unwrap_or_else(|| panic!("test string not representable in CP850: {s}"))
            }
            _ => {
                let enc = cp.encoding_rs().unwrap();
                let (bytes, _, had_err) = enc.encode(s);
                assert!(!had_err, "test string not representable in {cp:?}: {s}");
                bytes.into_owned()
            }
        }
    }

    #[test]
    fn resolves_protocol_layer_0x7075_bit11_and_0x5c_safely() {
        // CP932 "Pop Rabbits/表紙.png" -> '表' = 0x95 0x5C (ASCII backslash trail byte!)
        let raw_cp932 = encode_with(ArchiveCodepage::Cp932, "Pop Rabbits/表紙.png");
        assert!(raw_cp932.contains(&b'\\'), "表 must contain 0x5C trail byte");

        let entries = [RawEntryName {
            raw_bytes: &raw_cp932,
            utf8_flag: false,
            unicode_path_extra: None,
        }];
        let (names, detected) =
            resolve_entry_names(&entries, FilenameEncoding::Auto, &CrossEntropyDetector)
                .unwrap();
        assert_eq!(detected, Some(ArchiveCodepage::Cp932));
        assert_eq!(names[0], "Pop Rabbits/表紙.png");
        assert!(!names[0].contains('\\'), "0x5C trail byte must NOT survive as separator");

        // Verified 0x7075 extra field overrides raw legacy bytes deterministically.
        let mut upath_payload = vec![1u8];
        upath_payload.extend_from_slice(&crc32fast::hash(&raw_cp932).to_le_bytes());
        upath_payload.extend_from_slice("Pop Rabbits/表紙_exact.png".as_bytes());
        let parsed = parse_infozip_upath(&raw_cp932, &upath_payload);
        assert_eq!(parsed, Some("Pop Rabbits/表紙_exact.png"));

        // Corrupt CRC in 0x7075 must be rejected!
        let mut bad_payload = upath_payload.clone();
        bad_payload[1] ^= 0xFF;
        assert_eq!(parse_infozip_upath(&raw_cp932, &bad_payload), None);
    }

    #[test]
    fn detects_multilingual_archives_across_15_codepages() {
        let cases: &[(&str, ArchiveCodepage, &[&str])] = &[
            ("gbk_zh", ArchiveCodepage::Gbk, &["项目文档/需求说明书.docx", "测试报告.xlsx"]),
            ("gbk_short", ArchiveCodepage::Gbk, &["测试.txt"]),
            ("gbk_bilingual", ArchiveCodepage::Gbk, &["おまけ/", "おまけ/あいすくりいむ.zip", "おまけ/关于觉妖怪的事.txt"]),
            ("cp932_ja", ArchiveCodepage::Cp932, &["新規フォルダ/取扱説明書.pdf", "画像_001.png"]),
            ("cp932_halfwidth_brackets", ArchiveCodepage::Cp932, &["(一般小説) ゼロの使い魔 第20巻 ｢古深淵の聖地｣/00001.jpg"]),
            ("cp932_iter_mark", ArchiveCodepage::Cp932, &["幽々子様/1.png"]),
            ("big5_zh", ArchiveCodepage::Big5, &["繁體中文資料夾/軟體安裝說明.txt", "系統設定檔.ini"]),
            ("big5_short", ArchiveCodepage::Big5, &["說明.txt"]),
            ("cp949_ko", ArchiveCodepage::Cp949, &["설치파일/게임설명서.txt", "한글패치.exe"]),
            ("cp949_short", ArchiveCodepage::Cp949, &["한글.txt"]),
            ("euc_jp", ArchiveCodepage::EucJp, &["日本語ドキュメント/変更履歴.txt", "設定手順書.md"]),
            ("cp1251_ru", ArchiveCodepage::Cp1251, &["Документы/Отчёт_за_год.docx", "Музыка/Любимые_песни.mp3"]),
            ("koi8r_ru", ArchiveCodepage::Koi8R, &["Документы/Отчёт_за_год.docx", "Архив/Инструкция.txt"]),
            ("cp866_ru", ArchiveCodepage::Cp866, &["Документы/Отчёт_за_год.docx", "Программы/Лицензия.txt"]),
            ("cp1252_fr", ArchiveCodepage::Cp1252, &["Documents/Résumé_étude_économique.pdf", "Café.txt"]),
            ("cp1252_es", ArchiveCodepage::Cp1252, &["Documentación/Información_técnica.pdf", "Año_Niño.docx"]),
            ("cp850_fr", ArchiveCodepage::Cp850, &["Documents/Résumé_étude_économique.pdf", "Déclaration_impôts.docx"]),
            ("cp1250_pl", ArchiveCodepage::Cp1250, &["Dokumenty/Załącznik_zdjęcia_Łódź.jpg", "Oświadczenie.pdf"]),
            ("cp1254_tr", ArchiveCodepage::Cp1254, &["Belgeler/İstanbul_Öğrenci_Başvuru.pdf"]),
            ("cp1253_el", ArchiveCodepage::Cp1253, &["Έγγραφα/Ελληνικά_Αρχείο_Δεδομένων.pdf"]),
            ("macroman_fr", ArchiveCodepage::MacRoman, &["Documents/Résumé_été_à_Montréal.pdf"]),
        ];

        for &(label, expected_cp, names) in cases {
            let encoded: Vec<Vec<u8>> = names.iter().map(|n| encode_with(expected_cp, n)).collect();
            let refs: Vec<&[u8]> = encoded.iter().map(Vec::as_slice).collect();
            let got = CrossEntropyDetector.detect(&refs);
            // Verify lossless exact Unicode equivalence!
            for (orig, raw) in names.iter().zip(encoded.iter()) {
                let dec = got.decode_strict(raw).unwrap_or_default();
                assert_eq!(
                    &dec, orig,
                    "case '{label}': expected {expected_cp:?}, got {got:?} ('{dec}' != '{orig}')"
                );
            }
        }
    }
}
