use std::fmt;

use anymount_core::{VfsError, VfsErrorKind, VfsResult};
use encoding_rs::{
    BIG5, EUC_JP, EUC_KR, Encoding, GB18030, IBM866, KOI8_R, MACINTOSH, SHIFT_JIS, UTF_8,
    WINDOWS_874, WINDOWS_1250, WINDOWS_1251, WINDOWS_1252, WINDOWS_1253, WINDOWS_1254,
    WINDOWS_1255, WINDOWS_1256, WINDOWS_1257, WINDOWS_1258,
};
use oem_cp::code_table::{DECODING_TABLE_CP437, DECODING_TABLE_CP850};
use oem_cp::decode_string_complete_table;

mod detector;

pub use detector::CrossEntropyDetector;

/// Maximum pooled non-ASCII bytes fed to automatic filename encoding detection.
pub(crate) const MAX_POOL_BYTES: usize = 8192;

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
    pub(crate) const fn is_multibyte_cjk(self) -> bool {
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
