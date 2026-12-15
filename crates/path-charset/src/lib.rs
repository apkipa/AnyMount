//! `0x5C`-safe legacy charset detection and decoding for short path and filename pools.
//!
//! Unlike prose-oriented character-set detectors, `path-charset` pools non-ASCII segments across a
//! batch of short raw paths (splitting only on `/`, stripping ASCII extensions, and preserving
//! `0x5C` trail bytes used by CP932/GBK/Big5 "dame-moji" characters such as `表 = 0x95 0x5C`).

use std::fmt;
use std::str::FromStr;

use encoding_rs::{
    BIG5, EUC_JP, EUC_KR, Encoding, GB18030, IBM866, KOI8_R, MACINTOSH, SHIFT_JIS, UTF_8,
    WINDOWS_874, WINDOWS_1250, WINDOWS_1251, WINDOWS_1252, WINDOWS_1253, WINDOWS_1254,
    WINDOWS_1255, WINDOWS_1256, WINDOWS_1257, WINDOWS_1258,
};
use oem_cp::code_table::{DECODING_TABLE_CP437, DECODING_TABLE_CP850};
use oem_cp::decode_string_complete_table;

mod detector;

pub use detector::CrossEntropyDetector;

/// Maximum pooled non-ASCII bytes fed to automatic charset detection.
pub(crate) const MAX_POOL_BYTES: usize = 8192;

/// Errors returned by charset label parsing or strict UTF-8 path resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CharsetError {
    /// The caller supplied an unknown or unsupported charset label.
    UnsupportedCharset(String),
    /// Strict UTF-8 policy (`CharsetPolicy::Fixed(Charset::Utf8)`) encountered non-UTF-8 bytes.
    InvalidUtf8Path,
}

impl fmt::Display for CharsetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedCharset(label) => {
                write!(f, "unsupported path charset: '{label}'")
            }
            Self::InvalidUtf8Path => {
                f.write_str("non-UTF-8 path bytes under encoding='utf-8'")
            }
        }
    }
}

impl std::error::Error for CharsetError {}

/// Character sets supported for explicit selection and automatic legacy detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Charset {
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
    /// IBM437 / CP437 (Original DOS/OEM).
    Cp437,
    /// Legacy macOS MacRoman.
    MacRoman,
}

impl Charset {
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

    pub fn parse(label: &str) -> Result<Self, CharsetError> {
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
            _ => Err(CharsetError::UnsupportedCharset(label.to_string())),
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

    /// Strict lossless decode: returns `None` if ANY byte sequence is invalid in this charset.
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

    /// Lossy fallback decode used only if a mixed-encoding batch contains an unmapped entry.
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

    /// Whether non-ASCII characters in this charset are primarily 2-byte CJK sequences
    /// (for Shannon bits-per-raw-byte normalization).
    pub(crate) const fn is_multibyte_cjk(self) -> bool {
        matches!(
            self,
            Self::Gbk | Self::Cp932 | Self::Big5 | Self::Cp949 | Self::EucJp
        )
    }
}

impl fmt::Display for Charset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.canonical_name())
    }
}

impl FromStr for Charset {
    type Err = CharsetError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// User-facing decoding policy for a batch of raw paths or filenames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CharsetPolicy {
    /// Honour explicit UTF-8 overrides/hints and valid UTF-8 fast-paths, then pool remaining
    /// legacy non-UTF-8 paths for automatic detection.
    #[default]
    Auto,
    /// Unconditionally decode raw path bytes with this charset (overriding hints/metadata).
    Fixed(Charset),
}

impl CharsetPolicy {
    pub fn parse(s: &str) -> Result<Self, CharsetError> {
        if s.trim().eq_ignore_ascii_case("auto") {
            Ok(Self::Auto)
        } else {
            Ok(Self::Fixed(Charset::parse(s)?))
        }
    }
}

impl FromStr for CharsetPolicy {
    type Err = CharsetError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Pluggable detector for pools of legacy non-UTF-8 raw path bytes.
pub trait CharsetDetector: Send + Sync + fmt::Debug {
    fn detect(&self, legacy_samples: &[&[u8]]) -> Charset;
}

/// Descriptor for one raw path or filename in a batch.
#[derive(Debug, Clone, Copy)]
pub struct RawPath<'a> {
    pub raw_bytes: &'a [u8],
    /// Caller hint that `raw_bytes` should be UTF-8 (still strictly validated).
    pub hint_utf8: bool,
    /// Optional authoritative UTF-8 override (e.g. from a sidecar Unicode metadata field).
    pub override_utf8: Option<&'a str>,
}

impl<'a> RawPath<'a> {
    pub const fn new(raw_bytes: &'a [u8]) -> Self {
        Self {
            raw_bytes,
            hint_utf8: false,
            override_utf8: None,
        }
    }
}

/// Resolves every raw path in a batch into UTF-8 BEFORE any `\` -> `/` path splitting,
/// preventing CP932/GBK/Big5 `0x5C` trail-byte ("dame-moji") corruption.
///
/// Returns `(decoded_paths, detected_legacy_charset)`.
pub fn resolve_paths(
    entries: &[RawPath<'_>],
    policy: CharsetPolicy,
    detector: &dyn CharsetDetector,
) -> Result<(Vec<String>, Option<Charset>), CharsetError> {
    match policy {
        CharsetPolicy::Fixed(cp) => {
            let mut out = Vec::with_capacity(entries.len());
            for e in entries {
                let s = if cp == Charset::Utf8 {
                    cp.decode_strict(e.raw_bytes)
                        .ok_or(CharsetError::InvalidUtf8Path)?
                } else {
                    cp.decode_strict(e.raw_bytes)
                        .unwrap_or_else(|| cp.decode_lossy(e.raw_bytes))
                };
                out.push(s);
            }
            return Ok((out, Some(cp)));
        }
        CharsetPolicy::Auto => {}
    }

    let mut resolved: Vec<Option<String>> = vec![None; entries.len()];
    let mut legacy_indices: Vec<usize> = Vec::new();
    let mut legacy_samples: Vec<&[u8]> = Vec::new();

    for (i, e) in entries.iter().enumerate() {
        // 1. Authoritative UTF-8 override (e.g. verified Unicode sidecar field).
        if let Some(override_str) = e.override_utf8 {
            resolved[i] = Some(override_str.to_string());
            continue;
        }
        // 2. Caller UTF-8 hint (validated strictly).
        if e.hint_utf8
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
        // 4. Strict valid UTF-8 without explicit hint.
        if let Ok(s) = std::str::from_utf8(e.raw_bytes) {
            resolved[i] = Some(s.to_string());
            continue;
        }
        // 5. Legacy non-UTF-8 path -> pool for batch-level detection.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_with(cp: Charset, s: &str) -> Vec<u8> {
        match cp {
            Charset::Utf8 => s.as_bytes().to_vec(),
            Charset::Cp437 => {
                oem_cp::encode_string_checked(s, &oem_cp::code_table::ENCODING_TABLE_CP437)
                    .unwrap_or_else(|| panic!("test string not representable in CP437: {s}"))
            }
            Charset::Cp850 => {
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
    fn resolves_0x5c_trail_bytes_overrides_and_errors_safely() {
        // CP932 "Pop Rabbits/表紙.png" -> '表' = 0x95 0x5C (ASCII backslash trail byte!)
        let raw_cp932 = encode_with(Charset::Cp932, "Pop Rabbits/表紙.png");
        assert!(raw_cp932.contains(&b'\\'), "表 must contain 0x5C trail byte");

        let entries = [RawPath::new(&raw_cp932)];
        let (names, detected) =
            resolve_paths(&entries, CharsetPolicy::Auto, &CrossEntropyDetector).unwrap();
        assert_eq!(detected, Some(Charset::Cp932));
        assert_eq!(names[0], "Pop Rabbits/表紙.png");
        assert!(
            !names[0].contains('\\'),
            "0x5C trail byte must NOT survive as separator"
        );

        // Explicit UTF-8 override wins under Auto policy.
        let override_entries = [RawPath {
            raw_bytes: &raw_cp932,
            hint_utf8: false,
            override_utf8: Some("Pop Rabbits/表紙_exact.png"),
        }];
        let (overridden, det_none) =
            resolve_paths(&override_entries, CharsetPolicy::Auto, &CrossEntropyDetector).unwrap();
        assert_eq!(det_none, None);
        assert_eq!(overridden[0], "Pop Rabbits/表紙_exact.png");

        // Standalone CharsetError surface.
        assert_eq!(
            Charset::parse("bogus-9999"),
            Err(CharsetError::UnsupportedCharset("bogus-9999".to_string()))
        );
        assert_eq!(
            resolve_paths(
                &entries,
                CharsetPolicy::Fixed(Charset::Utf8),
                &CrossEntropyDetector,
            ),
            Err(CharsetError::InvalidUtf8Path)
        );
    }

    #[test]
    fn detects_multilingual_path_pools_across_15_charsets() {
        let cases: &[(&str, Charset, &[&str])] = &[
            ("gbk_zh", Charset::Gbk, &["项目文档/需求说明书.docx", "测试报告.xlsx"]),
            ("gbk_short", Charset::Gbk, &["测试.txt"]),
            ("gbk_bilingual", Charset::Gbk, &["おまけ/", "おまけ/あいすくりいむ.zip", "おまけ/关于觉妖怪的事.txt"]),
            ("cp932_ja", Charset::Cp932, &["新規フォルダ/取扱説明書.pdf", "画像_001.png"]),
            ("cp932_halfwidth_brackets", Charset::Cp932, &["(一般小説) ゼロの使い魔 第20巻 ｢古深淵の聖地｣/00001.jpg"]),
            ("cp932_iter_mark", Charset::Cp932, &["幽々子様/1.png"]),
            ("big5_zh", Charset::Big5, &["繁體中文資料夾/軟體安裝說明.txt", "系統設定檔.ini"]),
            ("big5_short", Charset::Big5, &["說明.txt"]),
            ("cp949_ko", Charset::Cp949, &["설치파일/게임설명서.txt", "한글패치.exe"]),
            ("cp949_short", Charset::Cp949, &["한글.txt"]),
            ("euc_jp", Charset::EucJp, &["日本語ドキュメント/変更履歴.txt", "設定手順書.md"]),
            ("cp1251_ru", Charset::Cp1251, &["Документы/Отчёт_за_год.docx", "Музыка/Любимые_песни.mp3"]),
            ("koi8r_ru", Charset::Koi8R, &["Документы/Отчёт_за_год.docx", "Архив/Инструкция.txt"]),
            ("cp866_ru", Charset::Cp866, &["Документы/Отчёт_за_год.docx", "Программы/Лицензия.txt"]),
            ("cp1252_fr", Charset::Cp1252, &["Documents/Résumé_étude_économique.pdf", "Café.txt"]),
            ("cp1252_es", Charset::Cp1252, &["Documentación/Información_técnica.pdf", "Año_Niño.docx"]),
            ("cp850_fr", Charset::Cp850, &["Documents/Résumé_étude_économique.pdf", "Déclaration_impôts.docx"]),
            ("cp1250_pl", Charset::Cp1250, &["Dokumenty/Załącznik_zdjęcia_Łódź.jpg", "Oświadczenie.pdf"]),
            ("cp1254_tr", Charset::Cp1254, &["Belgeler/İstanbul_Öğrenci_Başvuru.pdf"]),
            ("cp1253_el", Charset::Cp1253, &["Έγγραφα/Ελληνικά_Αρχείο_Δεδομένων.pdf"]),
            ("macroman_fr", Charset::MacRoman, &["Documents/Résumé_été_à_Montréal.pdf"]),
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
