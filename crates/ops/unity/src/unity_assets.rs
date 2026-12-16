//! Layer 2 Unity `SerializedFile` driver (`format = "unity_assets"`).
//!
//! Unpacks standalone Unity `.assets`, `level*`, `globalgamemanagers`, and nested `CAB-*`
//! serialized files (e.g. inside `unityfs` AssetBundles) using embedded TPK fallback TypeTrees:
//! - `_manifest.json`: Unity version, platform, endianness, class counts, externals, and
//!   `AssetBundle.m_Container` asset-path mappings (when present).
//! - `TextAsset/<name>.txt` or `.bytes`: zero-copy subrange directly into `m_Script`.
//! - `Texture2D`, `AudioClip`, `Font`, `Mesh`, `VideoClip`, `Shader`: compact `<name>.meta.json`
//!   plus zero-copy `<name>.raw` / `<name>.resource` sliced either from inline `TypelessData`
//!   or lazily from companion `.resS` / `.resource` sibling blobs via `open_entry_with_siblings`.
//! - All other objects (including stripped `MonoBehaviour`, `GameObject`, `Material`, `Sprite`):
//!   zero-copy `<Class>/<name>__<path_id>.bin` raw serialized object bytes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, OnceLock};

use anymount_archive::{
    ArchiveEntryMeta, ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveToc, ArchiveTree,
    ArchiveTreeBuilder, BlobPlanReadSeek, DecodedEntryCache, DecodedEntryKey, FormatOptionChoice,
    FormatOptionSpec, SiblingDep, SiblingResolver, open_sibling_blocking, validate_sibling_name,
};
use anymount_core::{
    BlobFingerprint, BlobPlan, Bytes, IoCtx, LogicalRange, MaybeAsync, NodeKey, VfsError,
    VfsErrorKind, VfsResult,
};
use rabex::files::SerializedFile;
use rabex::files::serializedfile::{Endianness, ObjectInfo};
use rabex::objects::{ClassId, PPtr};
use rabex::tpk::TpkTypeTreeBlob;
use rabex::typetree::typetree_cache::sync::TypeTreeCache;
use rabex::typetree::{TypeTreeNode, TypetreeNodeKind};
use serde::Deserialize;

use crate::texture::{UnityTextureBmpSpec, open_texture_as_bmp};
use crate::{PatchedReadSeek, normalize_unity_version_same_len};

const DOMAIN_UNITY_ASSETS: u64 = 0x554E_4954_5941_5353; // "UNITYASS"
const DOMAIN_UNITY_SIBLINGS: u64 = 0x554E_4954_5953_4942; // "UNITYSIB"
const ALIGN_BYTES_FLAG: i32 = 1 << 14;
const MAX_ARRAY_JSON_PREVIEW: usize = 16;
const MAX_TEXT_PEEK_BYTES: usize = 256;
const MAX_INLINE_META_TOTAL: usize = 16 * 1024 * 1024;

/// Layer 2 Unity SerializedFile format (`"unity_assets"`).
#[derive(Debug, Clone, Copy, Default)]
pub struct UnityAssetsFormat;

fn shared_tpk() -> &'static TypeTreeCache<TpkTypeTreeBlob> {
    static TPK: OnceLock<TypeTreeCache<TpkTypeTreeBlob>> = OnceLock::new();
    TPK.get_or_init(TypeTreeCache::embedded)
}

#[derive(Debug, Clone)]
enum UnityAssetEntry {
    InlineBytes(Bytes),
    ArchiveSlice {
        offset: u64,
        size: u64,
        texture_bmp: Option<UnityTextureBmpSpec>,
    },
    SiblingSlice {
        sibling_name: Arc<str>,
        offset: u64,
        size: u64,
        texture_bmp: Option<UnityTextureBmpSpec>,
    },
}

struct UnityAssetsToc {
    tree: ArchiveTree,
    entries: Vec<UnityAssetEntry>,
    inline_bytes_total: usize,
    sibling_deps: Arc<[SiblingDep]>,
    sibling_deps_tag: u64,
    fingerprint: BlobFingerprint,
    memory_limit_bytes: u64,
    decode_pool: Arc<DecodedEntryCache>,
}

impl fmt::Debug for UnityAssetsToc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnityAssetsToc")
            .field("entries", &self.entries.len())
            .field("inline_bytes_total", &self.inline_bytes_total)
            .field("sibling_deps", &self.sibling_deps.len())
            .finish()
    }
}

impl ArchiveToc for UnityAssetsToc {
    fn tree(&self) -> &ArchiveTree {
        &self.tree
    }

    fn approx_bytes(&self) -> usize {
        self.tree.approx_bytes()
            + self.entries.len() * std::mem::size_of::<UnityAssetEntry>()
            + self.inline_bytes_total
    }

    fn open_entry(
        self: Arc<Self>,
        entry: &ArchiveEntryMeta,
        archive_plan: BlobPlan,
        archive_size: u64,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<BlobPlan>> {
        self.open_entry_with_siblings(entry, archive_plan, archive_size, None, ctx)
    }

    fn open_entry_with_siblings(
        self: Arc<Self>,
        entry: &ArchiveEntryMeta,
        archive_plan: BlobPlan,
        archive_size: u64,
        siblings: Option<Arc<dyn SiblingResolver>>,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<BlobPlan>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let Some(rec) = self.entries.get(entry.entry_id) else {
            return MaybeAsync::ready(Err(VfsError::not_found("unity_assets entry missing")));
        };
        match rec {
            UnityAssetEntry::InlineBytes(bytes) => {
                MaybeAsync::ready(Ok(BlobPlan::from_memory(bytes.clone())))
            }
            UnityAssetEntry::ArchiveSlice {
                offset,
                size,
                texture_bmp,
            } => {
                if offset.saturating_add(*size) > archive_size {
                    return MaybeAsync::ready(Err(VfsError::corrupt_archive(
                        "unity_assets slice exceeds serialized file size",
                    )));
                }
                let raw_plan = match archive_plan.subrange(LogicalRange::exact(*offset, *size)) {
                    Ok(p) => p,
                    Err(e) => return MaybeAsync::ready(Err(e)),
                };
                match texture_bmp {
                    Some(spec) => open_texture_as_bmp(
                        raw_plan,
                        *size,
                        *spec,
                        DecodedEntryKey {
                            fingerprint: self.fingerprint,
                            entry_index: entry.entry_id,
                        },
                        Arc::clone(&self.decode_pool),
                        self.memory_limit_bytes,
                        ctx,
                    ),
                    None => MaybeAsync::ready(Ok(raw_plan)),
                }
            }
            UnityAssetEntry::SiblingSlice {
                sibling_name,
                offset,
                size,
                texture_bmp,
            } => {
                let Some(resolver) = siblings else {
                    return MaybeAsync::ready(Err(VfsError::not_found(format!(
                        "companion Unity resource '{sibling_name}' unavailable without sibling resolver"
                    ))));
                };
                let sib_name = Arc::clone(sibling_name);
                let off = *offset;
                let sz = *size;
                let bmp_spec = *texture_bmp;
                let cache_key = DecodedEntryKey {
                    fingerprint: self.fingerprint,
                    entry_index: entry.entry_id,
                };
                let decode_pool = Arc::clone(&self.decode_pool);
                let memory_limit_bytes = self.memory_limit_bytes;
                let ctx_c = ctx.clone();
                MaybeAsync::pending(async move {
                    let sib = resolver.open_sibling(&sib_name, &ctx_c).await?.ok_or_else(|| {
                        VfsError::not_found(format!(
                            "companion Unity resource '{sib_name}' not found"
                        ))
                    })?;
                    if off.saturating_add(sz) > sib.size {
                        return Err(VfsError::corrupt_archive(format!(
                            "companion Unity resource '{sib_name}' slice ({off}+{sz}) exceeds size {}",
                            sib.size
                        )));
                    }
                    let raw_plan = sib.plan.subrange(LogicalRange::exact(off, sz))?;
                    match bmp_spec {
                        Some(spec) => {
                            open_texture_as_bmp(
                                raw_plan,
                                sz,
                                spec,
                                cache_key,
                                decode_pool,
                                memory_limit_bytes,
                                &ctx_c,
                            )
                            .await
                        }
                        None => Ok(raw_plan),
                    }
                })
            }
        }
    }

    fn sibling_deps(&self) -> &[SiblingDep] {
        &self.sibling_deps
    }

    fn sibling_deps_tag(&self) -> u64 {
        self.sibling_deps_tag
    }
}

/// Strict header probe for Unity `SerializedFile` (v9..=v25) to avoid false positives in
/// `detection = "magic"` mode while matching standalone `.assets`, `level*`, `globalgamemanagers`,
/// and nested `CAB-*` files.
pub(crate) fn looks_like_serialized_file(header: &[u8]) -> bool {
    if header.len() < 20 {
        return false;
    }
    let meta_size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let file_size = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    let version = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    let data_offset = u32::from_be_bytes([header[12], header[13], header[14], header[15]]);
    let endian = header[16];
    let reserved = [header[17], header[18], header[19]];

    if endian > 1 || reserved != [0, 0, 0] {
        return false;
    }
    if (9..=21).contains(&version) {
        return meta_size >= 16
            && file_size >= 48
            && meta_size < file_size
            && data_offset >= 20
            && data_offset <= file_size;
    }
    if (22..=25).contains(&version) {
        if meta_size != 0 || file_size != 0 || data_offset != 0 {
            return false;
        }
        if header.len() >= 32 {
            let meta64 = u32::from_be_bytes([header[20], header[21], header[22], header[23]]);
            let file64 = i64::from_be_bytes([
                header[24], header[25], header[26], header[27], header[28], header[29], header[30],
                header[31],
            ]);
            return meta64 >= 16 && file64 >= 48 && (meta64 as i64) < file64;
        }
        return true;
    }
    false
}

fn compute_sibling_deps_tag(deps: &[SiblingDep]) -> u64 {
    if deps.is_empty() {
        return 0;
    }
    let mut key = NodeKey::ROOT_SEED.derive(DOMAIN_UNITY_SIBLINGS);
    for dep in deps {
        key = key.derive_bytes(dep.name.as_bytes());
        match dep.fingerprint {
            None => key = key.derive(0),
            Some(fp) => {
                key = key
                    .derive(1)
                    .derive(fp.key.as_u64())
                    .derive(fp.size.unwrap_or(u64::MAX))
                    .derive(fp.transform_hash);
                if let Some(m) = fp.modified {
                    key = key.derive(m.secs() as u64).derive(m.nanos() as u64);
                }
                if let Some(c) = fp.changed {
                    key = key.derive(c.secs() as u64).derive(c.nanos() as u64);
                }
            }
        }
    }
    key.as_u64()
}

fn sanitize_segment(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(120));
    for ch in raw.chars() {
        if out.len() >= 110 {
            break;
        }
        if ch.is_control()
            || matches!(
                ch,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0'
            )
        {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn extract_sibling_basename(raw_path: &str) -> Option<&str> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let base = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .trim();
    validate_sibling_name(base).ok()
}

fn read_u32_e<R: Read>(r: &mut R, e: Endianness) -> std::io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(match e {
        Endianness::Little => u32::from_le_bytes(b),
        Endianness::Big => u32::from_be_bytes(b),
    })
}

fn read_u16_e<R: Read>(r: &mut R, e: Endianness) -> std::io::Result<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(match e {
        Endianness::Little => u16::from_le_bytes(b),
        Endianness::Big => u16::from_be_bytes(b),
    })
}

fn read_u64_e<R: Read>(r: &mut R, e: Endianness) -> std::io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(match e {
        Endianness::Little => u64::from_le_bytes(b),
        Endianness::Big => u64::from_be_bytes(b),
    })
}

fn read_f32_e<R: Read>(r: &mut R, e: Endianness) -> std::io::Result<f32> {
    Ok(f32::from_bits(read_u32_e(r, e)?))
}

fn read_f64_e<R: Read>(r: &mut R, e: Endianness) -> std::io::Result<f64> {
    Ok(f64::from_bits(read_u64_e(r, e)?))
}

fn align4<R: Seek>(r: &mut R, base_offset: u64) -> std::io::Result<()> {
    let pos = r.stream_position()?;
    let rel = pos.saturating_sub(base_offset);
    let rem = rel & 3;
    if rem != 0 {
        r.seek(SeekFrom::Current((4 - rem) as i64))?;
    }
    Ok(())
}

fn read_unity_string<R: Read + Seek>(
    r: &mut R,
    e: Endianness,
    base_offset: u64,
    obj_end: u64,
    max_len: usize,
) -> std::io::Result<Option<String>> {
    let pos = r.stream_position()?;
    if pos + 4 > obj_end {
        return Ok(None);
    }
    let len = read_u32_e(r, e)? as usize;
    let data_pos = r.stream_position()?;
    if len > max_len || data_pos + len as u64 > obj_end {
        return Ok(None);
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    align4(r, base_offset)?;
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

/// Fast zero-copy parse of `ClassId::TextAsset` (`m_Name` + `(script_offset, script_len)`).
fn parse_text_asset_slice<R: Read + Seek>(
    r: &mut R,
    e: Endianness,
    obj: &ObjectInfo,
) -> std::io::Result<Option<(String, u64, u64, bool)>> {
    let base = obj.m_Offset as u64;
    let end = base.saturating_add(obj.m_Size as u64);
    r.seek(SeekFrom::Start(base))?;
    let Some(name) = read_unity_string(r, e, base, end, 4096)? else {
        return Ok(None);
    };
    if r.stream_position()? + 4 > end {
        return Ok(None);
    }
    let script_len = read_u32_e(r, e)? as u64;
    let script_off = r.stream_position()?;
    if script_off.saturating_add(script_len) > end {
        return Ok(None);
    }
    // Peek up to 256 bytes to decide `.txt` vs `.bytes`
    let peek_len = (script_len as usize).min(MAX_TEXT_PEEK_BYTES);
    let mut peek = vec![0u8; peek_len];
    if peek_len > 0 {
        r.read_exact(&mut peek)?;
    }
    let is_utf8_text = !peek.contains(&0)
        && match std::str::from_utf8(&peek) {
            Ok(_) => true,
            Err(e) => peek_len < script_len as usize && e.error_len().is_none(),
        };
    Ok(Some((name, script_off, script_len, is_utf8_text)))
}

#[derive(Debug, Default)]
struct StreamRef {
    path: String,
    offset: u64,
    size: u64,
}

#[derive(Debug, Default)]
struct InspectedObject {
    name: Option<String>,
    meta: serde_json::Map<String, serde_json::Value>,
    inline_blob: Option<(u64, u64)>,
    stream_ref: Option<StreamRef>,
}

fn node_requires_align(node: &TypeTreeNode) -> bool {
    node.m_MetaFlag.is_some_and(|f| (f & ALIGN_BYTES_FLAG) != 0)
}

/// Zero-copy TypeTree walker: reads compact metadata fields into JSON while skipping inline
/// binary payloads (`TypelessData` / large byte arrays) by seeking and recording their file range!
fn walk_node<R: Read + Seek>(
    r: &mut R,
    node: &TypeTreeNode,
    e: Endianness,
    base: u64,
    obj_end: u64,
    depth: usize,
    out: &mut InspectedObject,
) -> std::io::Result<serde_json::Value> {
    if depth > 16 || r.stream_position()? > obj_end {
        return Ok(serde_json::Value::Null);
    }
    let val = match node.classify() {
        TypetreeNodeKind::Bool => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            serde_json::Value::Bool(b[0] != 0)
        }
        TypetreeNodeKind::U8 => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            serde_json::Value::from(b[0])
        }
        TypetreeNodeKind::I8 => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            serde_json::Value::from(b[0] as i8)
        }
        TypetreeNodeKind::U16 => serde_json::Value::from(read_u16_e(r, e)?),
        TypetreeNodeKind::I16 => serde_json::Value::from(read_u16_e(r, e)? as i16),
        TypetreeNodeKind::U32 => serde_json::Value::from(read_u32_e(r, e)?),
        TypetreeNodeKind::I32 => serde_json::Value::from(read_u32_e(r, e)? as i32),
        TypetreeNodeKind::U64 => serde_json::Value::from(read_u64_e(r, e)?),
        TypetreeNodeKind::I64 => serde_json::Value::from(read_u64_e(r, e)? as i64),
        TypetreeNodeKind::Float => {
            let v = read_f32_e(r, e)?;
            serde_json::Number::from_f64(v as f64)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null)
        }
        TypetreeNodeKind::Double => {
            let v = read_f64_e(r, e)?;
            serde_json::Number::from_f64(v)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null)
        }
        TypetreeNodeKind::Char => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            serde_json::Value::from(b[0])
        }
        TypetreeNodeKind::String => {
            let len = read_u32_e(r, e)? as u64;
            let data_off = r.stream_position()?;
            if data_off.saturating_add(len) > obj_end {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "string exceeds object bounds",
                ));
            }
            let v = if len <= 4096 {
                let mut buf = vec![0u8; len as usize];
                r.read_exact(&mut buf)?;
                let s = String::from_utf8_lossy(&buf).into_owned();
                if depth == 1 && node.m_Name == "m_Name" && !s.is_empty() {
                    out.name = Some(s.clone());
                }
                serde_json::Value::String(s)
            } else {
                r.seek(SeekFrom::Current(len as i64))?;
                if out.inline_blob.is_none() {
                    out.inline_blob = Some((data_off, len));
                }
                serde_json::json!({ "_bytes": len, "_offset": data_off })
            };
            align4(r, base)?;
            v
        }
        TypetreeNodeKind::Untyped => {
            let len = read_u32_e(r, e)? as u64;
            let data_off = r.stream_position()?;
            if data_off.saturating_add(len) > obj_end {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "TypelessData exceeds object bounds",
                ));
            }
            r.seek(SeekFrom::Current(len as i64))?;
            if len > 0 && out.inline_blob.is_none_or(|(_, prev)| len > prev) {
                out.inline_blob = Some((data_off, len));
            }
            serde_json::json!({ "_bytes": len, "_offset": data_off })
        }
        TypetreeNodeKind::ArrayWrapper => {
            let inner = &node.children[0];
            walk_array(r, inner, e, base, obj_end, depth + 1, out)?
        }
        TypetreeNodeKind::Array => walk_array(r, node, e, base, obj_end, depth + 1, out)?,
        TypetreeNodeKind::Map => {
            if let Some(arr) = node.children.first() {
                walk_array(r, arr, e, base, obj_end, depth + 1, out)?
            } else {
                serde_json::Value::Array(Vec::new())
            }
        }
        TypetreeNodeKind::Struct => {
            let mut map = serde_json::Map::new();
            for child in &node.children {
                let cv = walk_node(r, child, e, base, obj_end, depth + 1, out)?;
                map.insert(child.m_Name.clone(), cv);
            }
            // Capture Unity external resource references (`StreamingInfo` / `StreamedResource`)
            if node.m_Type == "StreamingInfo" || node.m_Name == "m_StreamData" {
                let offset = map.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
                let size = map.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                let path = map
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if size > 0 && !path.is_empty() {
                    out.stream_ref = Some(StreamRef { path, offset, size });
                }
            } else if node.m_Type == "StreamedResource" || node.m_Name == "m_Resource" {
                let offset = map.get("m_Offset").and_then(|v| v.as_u64()).unwrap_or(0);
                let size = map.get("m_Size").and_then(|v| v.as_u64()).unwrap_or(0);
                let path = map
                    .get("m_Source")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if size > 0 && !path.is_empty() {
                    out.stream_ref = Some(StreamRef { path, offset, size });
                }
            }
            serde_json::Value::Object(map)
        }
        TypetreeNodeKind::Empty | TypetreeNodeKind::TodoReferenced | TypetreeNodeKind::TodoType => {
            serde_json::Value::Null
        }
    };
    if node_requires_align(node) {
        align4(r, base)?;
    }
    Ok(val)
}

fn fixed_elem_size(node: &TypeTreeNode) -> Option<u64> {
    if node_requires_align(node) {
        return None;
    }
    match node.classify() {
        TypetreeNodeKind::Bool
        | TypetreeNodeKind::U8
        | TypetreeNodeKind::I8
        | TypetreeNodeKind::Char => Some(1),
        TypetreeNodeKind::U16 | TypetreeNodeKind::I16 => Some(2),
        TypetreeNodeKind::U32 | TypetreeNodeKind::I32 | TypetreeNodeKind::Float => Some(4),
        TypetreeNodeKind::U64 | TypetreeNodeKind::I64 | TypetreeNodeKind::Double => Some(8),
        _ => None,
    }
}

fn walk_array<R: Read + Seek>(
    r: &mut R,
    arr_node: &TypeTreeNode,
    e: Endianness,
    base: u64,
    obj_end: u64,
    depth: usize,
    out: &mut InspectedObject,
) -> std::io::Result<serde_json::Value> {
    let count = read_u32_e(r, e)? as usize;
    let Some(elem) = arr_node.children.get(1) else {
        return Ok(serde_json::Value::Array(Vec::new()));
    };
    let data_off = r.stream_position()?;

    // Fast skip for primitive byte/numeric arrays (e.g. Font.m_FontData, Mesh.m_IndexBuffer)
    if let Some(elem_sz) = fixed_elem_size(elem) {
        let total_bytes = (count as u64).saturating_mul(elem_sz);
        if data_off.saturating_add(total_bytes) > obj_end {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "primitive array exceeds object bounds",
            ));
        }
        if count > MAX_ARRAY_JSON_PREVIEW {
            r.seek(SeekFrom::Current(total_bytes as i64))?;
            if elem_sz == 1 && total_bytes > 0 && out.inline_blob.is_none_or(|(_, p)| total_bytes > p)
            {
                out.inline_blob = Some((data_off, total_bytes));
            }
            if node_requires_align(arr_node) {
                align4(r, base)?;
            }
            return Ok(serde_json::json!({ "_len": count, "_bytes": total_bytes, "_offset": data_off }));
        }
    }

    let mut preview = Vec::with_capacity(count.min(MAX_ARRAY_JSON_PREVIEW));
    for i in 0..count {
        if r.stream_position()? > obj_end {
            break;
        }
        let item = walk_node(r, elem, e, base, obj_end, depth + 1, out)?;
        if i < MAX_ARRAY_JSON_PREVIEW {
            preview.push(item);
        }
    }
    if node_requires_align(arr_node) {
        align4(r, base)?;
    }
    if count > MAX_ARRAY_JSON_PREVIEW {
        Ok(serde_json::json!({ "_len": count, "_preview": preview }))
    } else {
        Ok(serde_json::Value::Array(preview))
    }
}

fn inspect_rich_object<R: Read + Seek>(
    file: &SerializedFile,
    obj: &ObjectInfo,
    tpk: &TypeTreeCache<TpkTypeTreeBlob>,
    r: &mut R,
) -> Option<InspectedObject> {
    let tt = file.get_typetree_for(obj, tpk).ok()?;
    let base = obj.m_Offset as u64;
    let obj_end = base.saturating_add(obj.m_Size as u64);
    r.seek(SeekFrom::Start(base)).ok()?;
    let mut out = InspectedObject::default();
    if let Ok(serde_json::Value::Object(map)) =
        walk_node(r, &tt, file.m_Header.m_Endianess, base, obj_end, 0, &mut out)
    {
        out.meta = map;
        Some(out)
    } else {
        None
    }
}

#[derive(Deserialize)]
struct AssetBundleAssetInfo {
    asset: PPtr,
}

#[derive(Deserialize)]
struct AssetBundleHeaderOnly {
    #[serde(default, rename = "m_Container")]
    container: Vec<(String, AssetBundleAssetInfo)>,
}

fn read_asset_bundle_container<R: Read + Seek>(
    file: &SerializedFile,
    tpk: &TypeTreeCache<TpkTypeTreeBlob>,
    r: &mut R,
) -> HashMap<i64, String> {
    let mut map = HashMap::new();
    for obj in file.objects() {
        if obj.m_ClassID == ClassId::AssetBundle
            && let Ok(ab) = file.read::<AssetBundleHeaderOnly>(obj, tpk, r)
        {
            for (path, info) in ab.container {
                if info.asset.m_FileID.is_local() && !path.is_empty() {
                    map.entry(info.asset.m_PathID).or_insert(path);
                }
            }
        }
    }
    map
}

fn extract_platform_blob_bytes(meta: &serde_json::Map<String, serde_json::Value>) -> Option<Vec<u8>> {
    let val = meta.get("m_PlatformBlob")?;
    let arr = match val {
        serde_json::Value::Array(a) => a,
        serde_json::Value::Object(map) => map.get("_preview")?.as_array()?,
        _ => return None,
    };
    if arr.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(item.as_u64()? as u8);
    }
    Some(out)
}

fn try_build_texture_bmp_spec(
    meta: &serde_json::Map<String, serde_json::Value>,
    raw_blob_len: u64,
    target_platform: i32,
) -> Option<UnityTextureBmpSpec> {
    let width = meta.get("m_Width")?.as_i64().and_then(|v| u32::try_from(v).ok())?;
    let height = meta.get("m_Height")?.as_i64().and_then(|v| u32::try_from(v).ok())?;
    let fmt_id = meta.get("m_TextureFormat")?.as_i64().and_then(|v| i32::try_from(v).ok())?;
    let pblob = extract_platform_blob_bytes(meta);
    UnityTextureBmpSpec::try_new(
        width,
        height,
        fmt_id,
        raw_blob_len,
        target_platform,
        pblob.as_deref(),
    )
}

fn is_rich_media_class(cid: ClassId) -> bool {
    matches!(
        cid,
        ClassId::Texture2D
            | ClassId::AudioClip
            | ClassId::Font
            | ClassId::Mesh
            | ClassId::VideoClip
            | ClassId::Shader
    )
}

fn match_allowed_ext(path: &str, allowed: &[&'static str]) -> Option<&'static str> {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let dot = base.rfind('.')?;
    let ext = &base[dot..];
    allowed
        .iter()
        .copied()
        .find(|cand| ext.eq_ignore_ascii_case(cand))
}

fn resolve_rich_media_ext(
    cid: ClassId,
    meta: &serde_json::Map<String, serde_json::Value>,
    asset_path: Option<&str>,
    unity_major: Option<u16>,
) -> &'static str {
    match cid {
        ClassId::VideoClip => {
            const VIDEO_EXTS: &[&str] = &[
                ".mp4", ".webm", ".ogv", ".mov", ".m4v", ".avi", ".mkv", ".wmv", ".mpg", ".mpeg",
                ".asf", ".dv", ".vp8",
            ];
            if let Some(orig) = meta.get("m_OriginalPath").and_then(|v| v.as_str())
                && let Some(ext) = match_allowed_ext(orig, VIDEO_EXTS)
            {
                return ext;
            }
            if let Some(ap) = asset_path
                && let Some(ext) = match_allowed_ext(ap, VIDEO_EXTS)
            {
                return ext;
            }
            ".raw"
        }
        ClassId::Font => {
            const FONT_EXTS: &[&str] = &[".ttf", ".otf", ".ttc", ".otc", ".woff", ".woff2"];
            if let Some(ap) = asset_path
                && let Some(ext) = match_allowed_ext(ap, FONT_EXTS)
            {
                return ext;
            }
            ".font.bin"
        }
        ClassId::AudioClip => {
            // Unity 5+ (2017..6000) uniformly packages AudioClip payloads in FMOD FSB5 containers.
            let is_unity5_plus = unity_major.is_some_and(|m| m >= 5)
                || meta.contains_key("m_CompressionFormat");
            if is_unity5_plus { ".fsb" } else { ".resource" }
        }
        _ => ".raw",
    }
}

fn quick_peek_name<R: Read + Seek>(
    file: &SerializedFile,
    obj: &ObjectInfo,
    tpk: &TypeTreeCache<TpkTypeTreeBlob>,
    r: &mut R,
) -> Option<String> {
    let tt = file.get_typetree_for(obj, tpk).ok()?;
    let first = tt.children.first()?;
    if first.m_Name == "m_Name" && first.m_Type == "string" {
        let base = obj.m_Offset as u64;
        let end = base.saturating_add(obj.m_Size as u64);
        r.seek(SeekFrom::Start(base)).ok()?;
        let name = read_unity_string(r, file.m_Header.m_Endianess, base, end, 512).ok()??;
        if !name.is_empty() {
            return Some(name);
        }
    }
    None
}

struct SiblingProbeMemo<'a> {
    resolver: Option<&'a dyn SiblingResolver>,
    ctx: &'a IoCtx,
    probed: BTreeMap<Arc<str>, Option<(BlobFingerprint, u64)>>,
}

impl<'a> SiblingProbeMemo<'a> {
    fn new(resolver: Option<&'a dyn SiblingResolver>, ctx: &'a IoCtx) -> Self {
        Self {
            resolver,
            ctx,
            probed: BTreeMap::new(),
        }
    }

    fn probe(&mut self, name: &str) -> VfsResult<Option<(BlobFingerprint, u64)>> {
        if let Some(cached) = self.probed.get(name) {
            return Ok(*cached);
        }
        let key: Arc<str> = Arc::from(name);
        let Some(res) = self.resolver else {
            self.probed.insert(key, None);
            return Ok(None);
        };
        let found = open_sibling_blocking(res, name, self.ctx)?
            .map(|sb| (sb.fingerprint, sb.size));
        self.probed.insert(key, found);
        Ok(found)
    }

    fn finish(self) -> (Arc<[SiblingDep]>, u64) {
        let deps: Vec<SiblingDep> = self
            .probed
            .into_iter()
            .map(|(name, opt)| SiblingDep {
                name,
                fingerprint: opt.map(|(fp, _)| fp),
            })
            .collect();
        let tag = compute_sibling_deps_tag(&deps);
        (Arc::from(deps), tag)
    }
}

/// Parses a Unity `SerializedFile`, falling back to same-length version-string normalization
/// when `rabex` rejects extended version tags such as Unity China (`2022.3.62f3c1`).
fn parse_serialized_file_compat<R: Read + Seek>(
    reader: &mut R,
) -> Result<(SerializedFile, Option<String>), std::io::Error> {
    let orig_err = match SerializedFile::from_reader(reader) {
        Ok(sf) => return Ok((sf, None)),
        Err(e) => e,
    };
    if !orig_err.to_string().contains("Could not parse unity version") {
        return Err(orig_err);
    }

    reader.seek(SeekFrom::Start(0))?;
    let mut probe = [0u8; 256];
    let mut got = 0usize;
    while got < probe.len() {
        let n = reader.read(&mut probe[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    if got < 24 {
        return Err(orig_err);
    }
    let header_ver = u32::from_be_bytes([probe[8], probe[9], probe[10], probe[11]]);
    let ver_off = if header_ver >= 22 {
        48usize
    } else if header_ver >= 9 {
        20usize
    } else {
        return Err(orig_err);
    };
    if ver_off >= got {
        return Err(orig_err);
    }
    let Some(nul_rel) = probe[ver_off..got].iter().position(|&b| b == 0) else {
        return Err(orig_err);
    };
    let raw_ver = &probe[ver_off..ver_off + nul_rel];
    let Some(patched) = normalize_unity_version_same_len(raw_ver) else {
        return Err(orig_err);
    };
    let raw_ver_str = String::from_utf8_lossy(raw_ver).into_owned();

    reader.seek(SeekFrom::Start(0))?;
    let mut patched_reader = PatchedReadSeek::new(&mut *reader, ver_off as u64, patched);
    let sf = SerializedFile::from_reader(&mut patched_reader)?;
    Ok((sf, Some(raw_ver_str)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextureOutputMode {
    Bmp,
    Raw,
}

impl TextureOutputMode {
    fn from_opts(opts: &ArchiveParseOpts) -> Self {
        match opts
            .format_options
            .get("unity_assets", "texture")
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("raw") => Self::Raw,
            _ => Self::Bmp,
        }
    }
}

impl ArchiveFormat for UnityAssetsFormat {
    fn id(&self) -> &str {
        "unity_assets"
    }

    fn display_name(&self) -> &str {
        "Unity SerializedFile (.assets / CAB-*)"
    }

    fn default_enabled(&self) -> bool {
        false
    }

    fn default_suffixes(&self) -> Vec<String> {
        vec![".assets".to_string(), ".sharedassets".to_string()]
    }

    fn matches_magic(&self, header: &[u8]) -> bool {
        looks_like_serialized_file(header)
    }

    fn format_option_specs(&self) -> Vec<FormatOptionSpec> {
        vec![FormatOptionSpec {
            key: "texture".to_string(),
            label: "Texture2D output".to_string(),
            description: "Decode supported Texture2D assets lazily to .bmp (8/24/32-bit) or expose original GPU .raw bytes.".to_string(),
            default: "bmp".to_string(),
            choices: vec![
                FormatOptionChoice::new("bmp", "BMP (lazy decoded)"),
                FormatOptionChoice::new("raw", "Raw GPU bytes (.raw)"),
            ],
        }]
    }

    fn validate_format_options(&self, opts: &BTreeMap<String, String>) -> Result<(), String> {
        for (k, v) in opts {
            match k.as_str() {
                "texture" => {
                    let norm = v.trim().to_ascii_lowercase();
                    if norm != "bmp" && norm != "raw" {
                        return Err(format!(
                            "invalid unity_assets.texture '{v}' (expected 'bmp' or 'raw')"
                        ));
                    }
                }
                other => {
                    return Err(format!(
                        "unknown unity_assets format option '{other}' (expected 'texture')"
                    ));
                }
            }
        }
        Ok(())
    }

    fn options_tag(&self, opts: &ArchiveParseOpts) -> u64 {
        let tex_tag = match TextureOutputMode::from_opts(opts) {
            TextureOutputMode::Bmp => 1u64,
            TextureOutputMode::Raw => 2u64,
        };
        NodeKey::ROOT_SEED
            .derive(DOMAIN_UNITY_ASSETS)
            .derive(opts.duplicate_policy.as_u64())
            .derive(tex_tag)
            .as_u64()
    }

    fn parse_toc(
        &self,
        input: ArchiveInput,
        opts: &ArchiveParseOpts,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Arc<dyn ArchiveToc>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let dup_policy = opts.duplicate_policy;
        let texture_mode = TextureOutputMode::from_opts(opts);
        let memory_limit_bytes = opts.memory_limit_bytes;
        let decode_pool = Arc::clone(&opts.decode_pool);
        let ctx_c = ctx.clone();

        MaybeAsync::pending(async move {
            blocking::unblock(move || -> VfsResult<Arc<dyn ArchiveToc>> {
                ctx_c.cancel.check()?;
                let mut reader =
                    BlobPlanReadSeek::new(input.plan.clone(), ctx_c.clone(), input.size);
                let (file, raw_unity_version) =
                    parse_serialized_file_compat(&mut reader).map_err(|e| {
                        VfsError::corrupt_archive(format!(
                            "failed to parse Unity SerializedFile: {e}"
                        ))
                    })?;

                // Extra sanity guard against non-Unity blobs matching loose heuristics.
                if file.m_Header.m_FileSize < 0
                    || file.m_Header.m_FileSize as u64 != input.size
                    || file.m_Header.m_DataOffset < 0
                    || file.m_Header.m_DataOffset as u64 > input.size
                {
                    return Err(VfsError::corrupt_archive(format!(
                        "Unity SerializedFile header size ({}) does not match blob size ({})",
                        file.m_Header.m_FileSize, input.size
                    )));
                }

                let tpk = shared_tpk();
                let container_paths = read_asset_bundle_container(&file, tpk, &mut reader);
                let mut sib_memo =
                    SiblingProbeMemo::new(input.siblings.as_deref(), &ctx_c);

                let mut builder = ArchiveTreeBuilder::new(dup_policy);
                let mut entries: Vec<UnityAssetEntry> = Vec::with_capacity(file.objects().len() + 1);
                let mut inline_bytes_total = 0usize;
                let mut class_counts: BTreeMap<String, usize> = BTreeMap::new();
                let mut used_paths: HashSet<String> = HashSet::new();

                let mut alloc_unique = |dir: &str, stem: &str, ext: &str, path_id: i64| -> String {
                    let candidate = format!("{dir}/{stem}{ext}");
                    let key = candidate.to_ascii_lowercase();
                    if used_paths.insert(key) {
                        candidate
                    } else {
                        let disamb = format!("{dir}/{stem}__{path_id}{ext}");
                        used_paths.insert(disamb.to_ascii_lowercase());
                        disamb
                    }
                };

                for obj in file.objects() {
                    ctx_c.cancel.check()?;
                    let class_name = obj
                        .m_ClassID
                        .name()
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("Class_{}", obj.m_ClassID.0));
                    *class_counts.entry(class_name.clone()).or_default() += 1;

                    let obj_off = obj.m_Offset as u64;
                    let obj_sz = obj.m_Size as u64;
                    if obj.m_Offset < 0 || obj_off.saturating_add(obj_sz) > input.size {
                        continue;
                    }

                    let container_hint = container_paths.get(&obj.m_PathID).map(|p| {
                        p.rsplit('/').next().unwrap_or(p).split('.').next().unwrap_or(p)
                    });
                    let fallback_stem = container_hint
                        .filter(|s| !s.is_empty())
                        .map(|s| sanitize_segment(s, "object"))
                        .unwrap_or_else(|| format!("obj_{}", obj.m_PathID));

                    // 1. TextAsset: zero-copy direct slice to `.txt` or `.bytes`
                    if obj.m_ClassID == ClassId::TextAsset
                        && let Ok(Some((name, script_off, script_len, is_utf8))) =
                            parse_text_asset_slice(&mut reader, file.m_Header.m_Endianess, obj)
                    {
                        let stem = if name.is_empty() {
                            fallback_stem
                        } else {
                            sanitize_segment(&name, &fallback_stem)
                        };
                        let ext = if is_utf8 { ".txt" } else { ".bytes" };
                        let vpath = alloc_unique("TextAsset", &stem, ext, obj.m_PathID);
                        let eid = entries.len();
                        if builder
                            .insert_file(&vpath, eid, script_len, input.timestamps)?
                            .is_some()
                        {
                            entries.push(UnityAssetEntry::ArchiveSlice {
                                offset: script_off,
                                size: script_len,
                                texture_bmp: None,
                            });
                        }
                        continue;
                    }

                    // 2. Rich media / streamed objects: `.meta.json` + zero-copy `.raw`/`.resource`
                    if is_rich_media_class(obj.m_ClassID)
                        && let Some(inspected) = inspect_rich_object(&file, obj, tpk, &mut reader)
                    {
                        let stem = inspected
                            .name
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .map(|s| sanitize_segment(s, &fallback_stem))
                            .unwrap_or(fallback_stem);

                        // Expose Texture2D as lazy `.bmp` when supported, else zero-copy raw slice
                        if let Some(sref) = &inspected.stream_ref {
                            if let Some(sib_base) = extract_sibling_basename(&sref.path)
                                && let Some((_, sib_size)) = sib_memo.probe(sib_base)?
                                && sref.offset.saturating_add(sref.size) <= sib_size
                            {
                                let bmp_spec = if texture_mode == TextureOutputMode::Bmp
                                    && obj.m_ClassID == ClassId::Texture2D
                                {
                                    try_build_texture_bmp_spec(
                                        &inspected.meta,
                                        sref.size,
                                        file.m_TargetPlatform.unwrap_or(0),
                                    )
                                } else {
                                    None
                                };
                                let (ext, out_size) = match &bmp_spec {
                                    Some(spec) => (".bmp", spec.bmp_file_size()),
                                    None => (
                                        resolve_rich_media_ext(
                                            obj.m_ClassID,
                                            &inspected.meta,
                                            container_paths.get(&obj.m_PathID).map(String::as_str),
                                            file.m_UnityVersion.as_ref().map(|v| v.major),
                                        ),
                                        sref.size,
                                    ),
                                };
                                let vpath = alloc_unique(&class_name, &stem, ext, obj.m_PathID);
                                let eid = entries.len();
                                if builder
                                    .insert_file(&vpath, eid, out_size, input.timestamps)?
                                    .is_some()
                                {
                                    entries.push(UnityAssetEntry::SiblingSlice {
                                        sibling_name: Arc::from(sib_base),
                                        offset: sref.offset,
                                        size: sref.size,
                                        texture_bmp: bmp_spec,
                                    });
                                }
                            }
                        } else if let Some((blob_off, blob_len)) = inspected.inline_blob {
                            let bmp_spec = if texture_mode == TextureOutputMode::Bmp
                                && obj.m_ClassID == ClassId::Texture2D
                            {
                                try_build_texture_bmp_spec(
                                    &inspected.meta,
                                    blob_len,
                                    file.m_TargetPlatform.unwrap_or(0),
                                )
                            } else {
                                None
                            };
                            let (ext, out_size) = match &bmp_spec {
                                Some(spec) => (".bmp", spec.bmp_file_size()),
                                None => (
                                    resolve_rich_media_ext(
                                        obj.m_ClassID,
                                        &inspected.meta,
                                        container_paths.get(&obj.m_PathID).map(String::as_str),
                                        file.m_UnityVersion.as_ref().map(|v| v.major),
                                    ),
                                    blob_len,
                                ),
                            };
                            let vpath = alloc_unique(&class_name, &stem, ext, obj.m_PathID);
                            let eid = entries.len();
                            if builder
                                .insert_file(&vpath, eid, out_size, input.timestamps)?
                                .is_some()
                            {
                                entries.push(UnityAssetEntry::ArchiveSlice {
                                    offset: blob_off,
                                    size: blob_len,
                                    texture_bmp: bmp_spec,
                                });
                            }
                        }

                        // Compact `.meta.json` (bounded total TOC memory)
                        if inline_bytes_total < MAX_INLINE_META_TOTAL {
                            let mut meta_doc = serde_json::Map::new();
                            meta_doc.insert("path_id".into(), serde_json::json!(obj.m_PathID));
                            meta_doc.insert("class_id".into(), serde_json::json!(obj.m_ClassID.0));
                            meta_doc.insert("class_name".into(), serde_json::json!(class_name));
                            if let Some(ap) = container_paths.get(&obj.m_PathID) {
                                meta_doc.insert("asset_path".into(), serde_json::json!(ap));
                            }
                            meta_doc.insert(
                                "fields".into(),
                                serde_json::Value::Object(inspected.meta),
                            );
                            if let Ok(json_vec) = serde_json::to_vec_pretty(&meta_doc) {
                                let json_len = json_vec.len();
                                if inline_bytes_total + json_len <= MAX_INLINE_META_TOTAL {
                                    let vpath =
                                        alloc_unique(&class_name, &stem, ".meta.json", obj.m_PathID);
                                    let eid = entries.len();
                                    if builder
                                        .insert_file(&vpath, eid, json_len as u64, input.timestamps)?
                                        .is_some()
                                    {
                                        inline_bytes_total += json_len;
                                        entries.push(UnityAssetEntry::InlineBytes(Bytes::from(
                                            json_vec,
                                        )));
                                    }
                                }
                            }
                        }
                        continue;
                    }

                    // 3. All other objects: zero-copy raw serialized object slice `.bin`
                    let stem = quick_peek_name(&file, obj, tpk, &mut reader)
                        .map(|n| sanitize_segment(&n, &fallback_stem))
                        .unwrap_or(fallback_stem);
                    let vpath = format!("{class_name}/{stem}__{}.bin", obj.m_PathID);
                    let eid = entries.len();
                    if builder
                        .insert_file(&vpath, eid, obj_sz, input.timestamps)?
                        .is_some()
                    {
                        entries.push(UnityAssetEntry::ArchiveSlice {
                            offset: obj_off,
                            size: obj_sz,
                            texture_bmp: None,
                        });
                    }
                }

                let (sibling_deps, sibling_deps_tag) = sib_memo.finish();

                // Synthesize `_manifest.json` summarizing the SerializedFile
                let externals: Vec<&str> = file
                    .m_Externals
                    .iter()
                    .map(|ext| ext.pathName.as_str())
                    .collect();
                let sibling_summary: BTreeMap<&str, bool> = sibling_deps
                    .iter()
                    .map(|d| (d.name.as_ref(), d.fingerprint.is_some()))
                    .collect();
                let manifest = serde_json::json!({
                    "unity_version": raw_unity_version
                        .or_else(|| file.m_UnityVersion.as_ref().map(ToString::to_string)),
                    "file_version": file.m_Header.m_Version,
                    "target_platform": file.m_TargetPlatform,
                    "endianness": match file.m_Header.m_Endianess {
                        Endianness::Little => "little",
                        Endianness::Big => "big",
                    },
                    "has_embedded_typetree": file.m_EnableTypeTree,
                    "object_count": file.objects().len(),
                    "class_counts": class_counts,
                    "externals": externals,
                    "companion_siblings": sibling_summary,
                    "asset_bundle_container": container_paths,
                });
                let manifest_bytes = Bytes::from(
                    serde_json::to_vec_pretty(&manifest)
                        .map_err(|e| VfsError::new(VfsErrorKind::Io, format!("manifest json: {e}")))?,
                );
                let manifest_len = manifest_bytes.len();
                let mid = entries.len();
                if builder
                    .insert_file("_manifest.json", mid, manifest_len as u64, input.timestamps)?
                    .is_some()
                {
                    inline_bytes_total += manifest_len;
                    entries.push(UnityAssetEntry::InlineBytes(manifest_bytes));
                }

                Ok(Arc::new(UnityAssetsToc {
                    tree: builder.finish(),
                    entries,
                    inline_bytes_total,
                    sibling_deps,
                    sibling_deps_tag,
                    fingerprint: input.fingerprint,
                    memory_limit_bytes,
                    decode_pool,
                }) as Arc<dyn ArchiveToc>)
            })
            .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rabex::UnityVersion;

    #[test]
    fn normalizes_unity_china_and_extended_versions_preserving_exact_byte_len() {
        let cases = [
            ("2022.3.62f3c1", (2022, 3, 62)),
            ("2021.3.45f1c1", (2021, 3, 45)),
            ("2022.3.62f3c12", (2022, 3, 62)),
            ("2022.3.62f3c", (2022, 3, 62)),
            ("2022.3.2c1", (2022, 3, 2)),
            ("2022.3.2t1", (2022, 3, 2)),
            ("2022.3.1e1", (2022, 3, 1)),
            ("2020.2.2f1\n2", (2020, 2, 2)),
        ];
        for (raw, expected_tuple) in cases {
            let norm = normalize_unity_version_same_len(raw.as_bytes())
                .unwrap_or_else(|| panic!("failed to normalize '{raw}'"));
            assert_eq!(norm.len(), raw.len(), "byte length must match for '{raw}'");
            let norm_str = std::str::from_utf8(&norm).unwrap();
            let parsed: UnityVersion = norm_str
                .parse()
                .unwrap_or_else(|e| panic!("rabex rejected normalized '{norm_str}': {e}"));
            assert_eq!(parsed.version_tuple(), expected_tuple);
        }
    }

    #[test]
    fn resolves_rich_media_extensions_from_metadata_without_io() {
        let mut vid_meta = serde_json::Map::new();
        vid_meta.insert(
            "m_OriginalPath".into(),
            serde_json::Value::String("Assets/Addressables/Movies/intro.MP4".into()),
        );
        assert_eq!(
            resolve_rich_media_ext(ClassId::VideoClip, &vid_meta, None, Some(2022)),
            ".mp4"
        );
        assert_eq!(
            resolve_rich_media_ext(
                ClassId::VideoClip,
                &serde_json::Map::new(),
                Some("Assets/Movies/intro.webm"),
                Some(2022)
            ),
            ".webm"
        );
        assert_eq!(
            resolve_rich_media_ext(
                ClassId::Font,
                &serde_json::Map::new(),
                Some("Assets/Fonts/NotoSans.otf"),
                Some(2022)
            ),
            ".otf"
        );
        assert_eq!(
            resolve_rich_media_ext(ClassId::AudioClip, &serde_json::Map::new(), None, Some(2022)),
            ".fsb"
        );
        assert_eq!(
            resolve_rich_media_ext(ClassId::AudioClip, &serde_json::Map::new(), None, Some(4)),
            ".resource"
        );
    }
}
