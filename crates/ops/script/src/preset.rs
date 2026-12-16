//! Built-in and user-defined Rhai script preset discovery, metadata parsing, and registry.
//!
//! Preset files are plain `.rhai` scripts with optional leading `//!` metadata comments:
//! ```rhai
//! //! @id cri_afs2
//! //! @name CRIWARE AWB (AFS2)
//! //! @suffix .awb
//! //! @magic "AFS2"
//! //! @description Unpack CRIWARE AFS2 wave banks into zero-copy .hca/.adx streams.
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anymount_archive::ArchiveRegistry;
use anymount_core::NodeKey;
use rhai::AST;

use crate::{DEFAULT_MAX_SCRIPT_OPS, ScriptFormat, rhai_api::base_sandbox_engine};

const BUILTIN_CRI_AFS2: &str = include_str!("../presets/cri_afs2.rhai");
const BUILTIN_CRI_ACB: &str = include_str!("../presets/cri_acb.rhai");
const MAX_MAGIC_BYTES: usize = 32;

/// Compact, single-source-of-truth Rhai script API reference displayed by CLI (`schema`) and WebUI.
pub const SCRIPT_API_QUICK_REF: &str = r#"Scope variables:
  r: BinaryReader            Primary archive cursor (LE default, pos = 0)
  archive_name: String       Archive filename (e.g. "sample_bgm.acb")
  archive_stem: String       Archive stem without extension (e.g. "sample_bgm")
  archive_size: i64          Archive byte size

BinaryReader methods (primary `r`, sibling readers, and `mem_reader`):
  r.len() / r.pos() / r.remaining() / r.eof()
  r.set_big_endian(bool) / r.seek(off) / r.seek_end(back) / r.skip(delta) / r.align(n)
  r.u8() / r.i8() / r.u16_le() / r.u16_be() / r.u16() / r.i16_le() / r.i16_be()
  r.u32_le() / r.u32_be() / r.u32() / r.i32_le() / r.i32_be() / r.i32()
  r.u64_le() / r.u64_be() / r.u64()
  r.bytes(n) / r.bytes_at(off, n) / r.assert_magic(s) / r.assert_magic_bytes(blob)
  r.find(s) / r.find_bytes(blob) / r.string(n[, enc]) / r.cstring([enc])
  r.slice(offset, len) -> Plan   Zero-copy slice bound to THIS reader (works on siblings too!)

Companion sibling files (scoped strictly to parent directory):
  open_sibling(filename) -> BinaryReader | ()
  open_ext(".awb")       -> BinaryReader | ()   Replace archive_name extension & open sibling

Cold-path helpers & encoding detection:
  mem_reader(blob) / from_hex(s) / to_blob(s) / crc32(blob)
  xor_bytes(blob, key_hex) / xor_bytes_raw(blob, key_blob)
  inflate_bytes(blob) / zlib_bytes(blob)
  decode_bytes(blob, enc) / detect_encoding([blob1, blob2, ...])

Composable hot-path Plans & emitters:
  plan_slice(off, len) / plan_sparse(len) / plan_memory(blob)
  plan_deflate(off, zsize, size) / plan_zlib(off, zsize, size) / plan_extents([plan, ...])
  plan.xor_hex(hex) / plan.xor_bytes(blob) / plan.deflate(size) / plan.zlib(size)
  emit(path, plan) / emit_dir(path) / emit_slice(path, off, len)
  emit_xor_slice(path, off, len, hex) / emit_deflate(path, off, z, s)
  emit_zlib(path, off, z, s) / emit_memory(path, blob) / emit_extents(path, [plan, ...])

Preset header comments (for <home>/scripts/<id>.rhai):
  //! @name Display Name
  //! @suffix .awb
  //! @magic "AFS2"            (quoted string with escapes or 0x... / hex:...)
  //! @description Short description"#;

/// Origin of a [`ScriptPreset`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresetOrigin {
    Builtin,
    User(PathBuf),
}

impl PresetOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::User(_) => "user",
        }
    }

    pub fn is_user(&self) -> bool {
        matches!(self, Self::User(_))
    }
}

/// Self-describing Rhai archive unpacker preset with a precompiled [`AST`] so instantiating
/// [`ScriptFormat`] across `ArchiveRegistry`, `unpack_script`, and Commander browse paths is O(1).
#[derive(Debug, Clone)]
pub struct ScriptPreset {
    pub id: String,
    pub name: String,
    pub description: String,
    pub suffixes: Vec<String>,
    pub magics: Vec<Vec<u8>>,
    pub source: String,
    pub script_hash: u64,
    pub(crate) ast: Arc<AST>,
    pub origin: PresetOrigin,
}

/// Validates a preset ID (`[a-z0-9_-]`, 1..=64 chars, no path traversal).
pub fn validate_preset_id(id: &str) -> Result<String, String> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("script preset id must be 1..=64 characters".to_string());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return Err(format!(
            "invalid script preset id '{trimmed}': only lowercase a-z, 0-9, '_', '-' allowed"
        ));
    }
    if matches!(trimmed, "zip" | "7z" | "rar" | "script") {
        return Err(format!(
            "script preset id '{trimmed}' conflicts with a reserved built-in format name"
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_magic_literal(raw: &str) -> Result<Vec<u8>, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("@magic must not be empty".to_string());
    }
    let out = if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        let inner = &s[1..s.len() - 1];
        let mut buf = Vec::with_capacity(inner.len());
        let bytes = inner.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                if i + 1 >= bytes.len() {
                    return Err("unterminated trailing '\\' escape in @magic string".to_string());
                }
                i += 1;
                match bytes[i] {
                    b'0' => buf.push(0),
                    b'n' => buf.push(b'\n'),
                    b'r' => buf.push(b'\r'),
                    b't' => buf.push(b'\t'),
                    b'\\' => buf.push(b'\\'),
                    b'"' => buf.push(b'"'),
                    b'x' => {
                        if i + 2 >= bytes.len() {
                            return Err("truncated \\xHH escape in @magic string".to_string());
                        }
                        let hex_pair = std::str::from_utf8(&bytes[i + 1..i + 3])
                            .map_err(|_| "invalid \\x escape in @magic")?;
                        let byte = u8::from_str_radix(hex_pair, 16)
                            .map_err(|_| format!("invalid \\x{hex_pair} escape in @magic"))?;
                        buf.push(byte);
                        i += 2;
                    }
                    other => {
                        return Err(format!(
                            "unsupported escape '\\{}' in @magic",
                            other as char
                        ));
                    }
                }
            } else {
                buf.push(bytes[i]);
            }
            i += 1;
        }
        if buf.is_empty() {
            return Err("@magic string must not be empty".to_string());
        }
        buf
    } else {
        let cleaned: String = s
            .strip_prefix("hex:")
            .or_else(|| s.strip_prefix("HEX:"))
            .or_else(|| s.strip_prefix("0x"))
            .or_else(|| s.strip_prefix("0X"))
            .unwrap_or(s)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if cleaned.is_empty() {
            return Err("@magic hex value must not be empty".to_string());
        }
        hex::decode(&cleaned).map_err(|e| format!("invalid @magic '{s}': {e}"))?
    };

    if out.len() > MAX_MAGIC_BYTES {
        return Err(format!(
            "@magic length {} exceeds {MAX_MAGIC_BYTES}-byte header probe limit",
            out.len()
        ));
    }
    Ok(out)
}

/// Parses leading `//! @key value` metadata headers from a `.rhai` preset script and compiles its
/// Rhai AST once for O(1) reuse.
pub fn parse_preset_source(
    fallback_id: &str,
    source: &str,
    origin: PresetOrigin,
) -> Result<ScriptPreset, String> {
    let mut id: Option<String> = None;
    let mut name: Option<String> = None;
    let mut description_lines: Vec<String> = Vec::new();
    let mut suffixes: Vec<String> = Vec::new();
    let mut magics: Vec<Vec<u8>> = Vec::new();

    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("//!") else {
            break;
        };
        let rest = rest.trim();
        if rest.is_empty() || !rest.starts_with('@') {
            continue;
        }
        let (tag, val) = match rest.split_once(char::is_whitespace) {
            Some((t, v)) => (t, v.trim()),
            None => (rest, ""),
        };
        match tag {
            "@id" if !val.is_empty() => {
                id = Some(validate_preset_id(val)?);
            }
            "@name" if !val.is_empty() => {
                name = Some(val.to_string());
            }
            "@suffix" | "@suffixes" => {
                for part in val.split(',') {
                    let s = part.trim();
                    if !s.is_empty() && !suffixes.iter().any(|x| x.eq_ignore_ascii_case(s)) {
                        suffixes.push(s.to_string());
                    }
                }
            }
            "@magic" => {
                magics.push(parse_magic_literal(val)?);
            }
            "@description" if !val.is_empty() => {
                description_lines.push(val.to_string());
            }
            _ => {}
        }
    }

    let final_id = match id {
        Some(v) => v,
        None => validate_preset_id(fallback_id)?,
    };
    let final_name = name.unwrap_or_else(|| final_id.clone());
    let description = description_lines.join(" ");

    let ast = base_sandbox_engine(DEFAULT_MAX_SCRIPT_OPS)
        .compile(source)
        .map_err(|e| format!("failed to compile script '{final_id}' Rhai AST: {e}"))?;
    let script_hash = NodeKey::ROOT_SEED.derive_bytes(source.as_bytes()).as_u64();

    Ok(ScriptPreset {
        id: final_id,
        name: final_name,
        description,
        suffixes,
        magics,
        source: source.to_string(),
        script_hash,
        ast: Arc::new(ast),
        origin,
    })
}

/// Collection of built-in and user-defined Rhai script presets.
#[derive(Debug, Default, Clone)]
pub struct ScriptPresetRegistry {
    presets: BTreeMap<String, ScriptPreset>,
}

impl ScriptPresetRegistry {
    /// Creates a registry populated with AnyMount's built-in script presets.
    pub fn builtin() -> Self {
        let mut reg = Self::default();
        for (fallback_id, src) in [("cri_afs2", BUILTIN_CRI_AFS2), ("cri_acb", BUILTIN_CRI_ACB)] {
            let preset = parse_preset_source(fallback_id, src, PresetOrigin::Builtin)
                .unwrap_or_else(|e| panic!("invalid built-in preset '{fallback_id}': {e}"));
            reg.presets.insert(preset.id.clone(), preset);
        }
        reg
    }

    /// Loads built-in presets and overlays any valid `*.rhai` files in `user_dir`.
    /// Invalid user scripts are skipped (warnings collected and returned in `errors`).
    pub fn load_with_user_dir(user_dir: &Path) -> (Self, Vec<String>) {
        let mut reg = Self::builtin();
        let mut errors = Vec::new();
        let Ok(entries) = fs::read_dir(user_dir) else {
            return (reg, errors);
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("rhai"))
            })
            .collect();
        files.sort();

        for path in files {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let fallback_id = stem.to_ascii_lowercase();
            let raw = match fs::read_to_string(&path) {
                Ok(s) => s,
                Err(e) => {
                    errors.push(format!("failed to read {}: {e}", path.display()));
                    continue;
                }
            };
            let preset = match parse_preset_source(&fallback_id, &raw, PresetOrigin::User(path.clone())) {
                Ok(p) => p,
                Err(e) => {
                    errors.push(format!("invalid script preset {}: {e}", path.display()));
                    continue;
                }
            };
            reg.presets.insert(preset.id.clone(), preset);
        }
        (reg, errors)
    }

    pub fn get(&self, id: &str) -> Option<&ScriptPreset> {
        self.presets.get(&id.to_ascii_lowercase())
    }

    pub fn list(&self) -> Vec<&ScriptPreset> {
        self.presets.values().collect()
    }

    /// Registers all presets with at least one suffix (or magic) into `archives` as opt-in
    /// (`default_enabled = false`) [`anymount_archive::ArchiveFormat`] drivers so `unpack` nodes
    /// can mix built-in ZIP/7z/RAR and script presets inside one fused `UnpackNode`.
    pub fn register_archive_formats(&self, archives: &mut ArchiveRegistry) {
        for preset in self.presets.values() {
            if preset.suffixes.is_empty() && preset.magics.is_empty() {
                continue;
            }
            archives.register(ScriptFormat::from_preset(preset).with_default_enabled(false));
        }
    }

    pub fn into_arc(self) -> Arc<Self> {
        Arc::new(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_magic_string_and_hex() {
        assert_eq!(parse_magic_literal(r#""AFS2""#).unwrap(), b"AFS2");
        assert_eq!(
            parse_magic_literal(r#""UnityFS\0""#).unwrap(),
            b"UnityFS\0"
        );
        assert_eq!(
            parse_magic_literal(r#""\x80\x00""#).unwrap(),
            vec![0x80, 0x00]
        );
        assert_eq!(parse_magic_literal("0x41465332").unwrap(), b"AFS2");
        assert_eq!(parse_magic_literal("hex:41 46 53 32").unwrap(), b"AFS2");
        // Reject unterminated trailing backslash, truncated \x, and >32B magics.
        assert!(parse_magic_literal(r#""ABC\""#).is_err());
        assert!(parse_magic_literal(r#""\x4""#).is_err());
        assert!(parse_magic_literal(&format!("\"{}\"", "A".repeat(33))).is_err());
    }

    #[test]
    fn preset_header_tags_require_exact_tag_match() {
        let src = "//! @identifier bogus\n//! @suffixes .awb, .acb\n//! @magic \"AFS2\"\nlet x = 1;\n";
        let p = parse_preset_source("demo", src, PresetOrigin::Builtin).unwrap();
        assert_eq!(p.id, "demo");
        assert_eq!(p.suffixes, vec![".awb", ".acb"]);
        assert_eq!(p.magics, vec![b"AFS2".to_vec()]);
    }

    #[test]
    fn builtin_presets_parse_and_compile() {
        let reg = ScriptPresetRegistry::builtin();
        let afs2 = reg.get("cri_afs2").expect("cri_afs2 preset");
        assert_eq!(afs2.suffixes, vec![".awb"]);
        assert_eq!(afs2.magics, vec![b"AFS2".to_vec()]);
        let _ = ScriptFormat::from_preset(afs2);

        let acb = reg.get("cri_acb").expect("cri_acb preset");
        assert_eq!(acb.suffixes, vec![".acb"]);
        assert_eq!(acb.magics, vec![b"@UTF".to_vec()]);
        let _ = ScriptFormat::from_preset(acb);
    }
}
