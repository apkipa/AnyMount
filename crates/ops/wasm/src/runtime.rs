//! Engine-agnostic WASM runtime sandbox (`anymount_wasm_v1` ABI).
//!
//! Backends:
//! - **`backend-wasmtime`** (default): Wasmtime Cranelift JIT with `+simd128` support,
//!   on-demand zero-idle-CPU epoch interruption (25 ms cancellation/timeout responsiveness),
//!   and per-instance 64 MiB linear-memory caps.
//! - **`backend-wasmi`** (optional lightweight fallback): pure-Rust `wasmi` interpreter
//!   with fuel metering and per-instance 64 MiB linear-memory caps.
//!
//! Security & resource invariants shared by both backends:
//! - Zero WASI / zero host filesystem / zero network imports.
//! - Guest linear memory capped per instance (`MAX_GUEST_MEMORY_BYTES = 64 MiB`).
//! - `CancelToken` checked in every host import callback (and every epoch tick in `wasmtime`).
//! - Transient `HostCallState` cleared on every call exit so pooled instances retain zero
//!   OS handles, `BlobPlan`s, or `FsNode`s.
//! - Affinity-pooled warm instances reuse per-file decoder state (e.g. HCA IMDCT overlap) across
//!   sequential reads while staying strictly bounded in memory.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anymount_core::{
    BlobExecutor, BlobFingerprint, BlobPlan, Bytes, FsNode, IoCtx, NodeAttrs, NodeKey, VfsError,
    VfsErrorKind, VfsPath, VfsPathRef, VfsResult,
};
use parking_lot::RwLock;

#[cfg(not(any(feature = "backend-wasmtime", feature = "backend-wasmi")))]
compile_error!(
    "anymount-op-wasm requires either feature 'backend-wasmtime' (default) or 'backend-wasmi'"
);

#[cfg(feature = "backend-wasmtime")]
pub use crate::backend_wasmtime::WasmModule;

#[cfg(all(feature = "backend-wasmi", not(feature = "backend-wasmtime")))]
pub use crate::backend_wasmi::WasmModule;

/// Name of the compiled-in WASM execution engine (`"wasmtime"` or `"wasmi"`).
#[cfg(feature = "backend-wasmtime")]
pub const ACTIVE_WASM_BACKEND: &str = "wasmtime";

/// Name of the compiled-in WASM execution engine (`"wasmtime"` or `"wasmi"`).
#[cfg(all(feature = "backend-wasmi", not(feature = "backend-wasmtime")))]
pub const ACTIVE_WASM_BACKEND: &str = "wasmi";

pub const SUPPORTED_ABI_VERSION: i32 = 1;
/// Name of the mandatory WASM Custom Section carrying plugin JSON metadata.
pub const WASM_DESCRIPTOR_SECTION: &str = "anymount.descriptor";
pub(crate) const MAX_GUEST_MEMORY_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_POOL_INSTANCES: usize = 8;
pub(crate) const MAX_PROBE_META_BYTES: usize = 4096;
pub(crate) const MAX_PROBE_SIBLINGS: usize = 32;
pub(crate) const MAX_SIBLING_READ_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_DESCRIPTOR_BYTES: usize = 64 * 1024;
pub(crate) const MAX_KV_ENTRIES: usize = 1024;
pub(crate) const MAX_KV_KEY_BYTES: usize = 128;
pub(crate) const MAX_KV_VAL_BYTES: usize = 4096;
pub(crate) const DOMAIN_WASM_MODULE: u64 = 0x5741_534D_4D4F_4421; // "WASMMOD!"
pub(crate) const DOMAIN_WASM_SIBLINGS: u64 = 0x5741_534D_5349_4253; // "WASMSIBS"
pub(crate) const DOMAIN_WASM_STATE: u64 = 0x5741_534D_5354_4154; // "WASMSTAT"

/// Execution-safety budgets applied per `probe` / `read_range` call.
///
/// - Under `backend-wasmtime`, `probe_timeout` and `read_timeout` bound wall-clock execution via
///   on-demand epoch ticks (without per-instruction fuel overhead).
/// - Under `backend-wasmi`, `probe_fuel` and `read_fuel` bound Wasm instructions per chunk call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WasmSandboxLimits {
    pub probe_timeout: Duration,
    pub read_timeout: Duration,
    pub probe_fuel: u64,
    pub read_fuel: u64,
}

impl Default for WasmSandboxLimits {
    fn default() -> Self {
        Self {
            probe_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(15),
            probe_fuel: 100_000_000,
            read_fuel: 500_000_000,
        }
    }
}

pub(crate) fn wasm_io_err(msg: impl Into<Box<str>>) -> VfsError {
    VfsError::new(VfsErrorKind::Io, msg)
}

/// Enumerated option declared by a WASM plugin parameter.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct WasmParamOption {
    pub value: String,
    pub label: String,
}

/// Scalar default value for a WASM plugin parameter.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(untagged)]
pub enum WasmParamDefault {
    Bool(bool),
    Int(i64),
    String(String),
}

/// Parameter value type declared in a plugin's `anymount.descriptor` custom section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WasmParamKind {
    String,
    Integer,
    Boolean,
    Enum,
    StringList,
}

/// Self-describing configuration parameter declared by a `.wasm` plugin.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct WasmParamSpec {
    pub key: String,
    pub label: String,
    pub kind: WasmParamKind,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub advanced: bool,
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    pub default: Option<WasmParamDefault>,
    #[serde(default)]
    pub placeholder: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub options: Vec<WasmParamOption>,
}

#[cfg(feature = "graph")]
impl WasmParamSpec {
    pub fn to_param_descriptor(&self) -> anymount_graph::ParamDescriptor {
        let kind = match self.kind {
            WasmParamKind::String => anymount_graph::ParamKind::String,
            WasmParamKind::Integer => anymount_graph::ParamKind::Integer,
            WasmParamKind::Boolean => anymount_graph::ParamKind::Boolean,
            WasmParamKind::Enum => anymount_graph::ParamKind::Enum,
            WasmParamKind::StringList => anymount_graph::ParamKind::StringList,
        };
        let default = self.default.as_ref().map(|d| match d {
            WasmParamDefault::Bool(b) => anymount_graph::ParamDefault::Bool(*b),
            WasmParamDefault::Int(n) => anymount_graph::ParamDefault::Int(*n),
            WasmParamDefault::String(s) => anymount_graph::ParamDefault::String(s.clone()),
        });
        anymount_graph::ParamDescriptor {
            key: self.key.clone(),
            label: self.label.clone(),
            kind,
            required: self.required,
            advanced: self.advanced,
            secret: self.secret,
            default,
            placeholder: self.placeholder.clone(),
            description: self.description.clone(),
            options: self
                .options
                .iter()
                .map(|o| anymount_graph::ParamOption::new(o.value.clone(), o.label.clone()))
                .collect(),
        }
    }
}

/// Self-describing metadata parsed directly from the `"anymount.descriptor"` WASM Custom Section
/// without JIT-compiling or instantiating the module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmPluginDescriptor {
    pub abi_version: i32,
    pub id: String,
    pub name: String,
    pub description: String,
    pub input_exts: Vec<String>,
    pub output_ext: String,
    pub params: Vec<WasmParamSpec>,
}

#[derive(serde::Deserialize)]
struct RawDescriptor {
    #[serde(default)]
    abi_version: i32,
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    input_exts: Vec<String>,
    #[serde(default)]
    output_ext: String,
    #[serde(default)]
    params: Vec<WasmParamSpec>,
}

fn read_uleb128(bytes: &[u8], pos: &mut usize) -> Result<u32, String> {
    let mut result = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        let Some(&b) = bytes.get(*pos) else {
            return Err("unexpected EOF while reading WASM LEB128".to_string());
        };
        *pos += 1;
        result |= ((b & 0x7F) as u32) << shift;
        if (b & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err("invalid WASM LEB128 integer".to_string())
}

/// Parses the mandatory `"anymount.descriptor"` WASM Custom Section in O(sections) without
/// compiling or instantiating the module.
pub fn parse_custom_section_descriptor(
    fallback_id: &str,
    wasm_bytes: &[u8],
) -> Result<WasmPluginDescriptor, String> {
    if wasm_bytes.len() < 8 || &wasm_bytes[..8] != b"\0asm\x01\x00\x00\x00" {
        return Err("invalid WASM binary header (expected \\0asm v1)".to_string());
    }
    let mut pos = 8usize;
    while pos < wasm_bytes.len() {
        let section_id = wasm_bytes[pos];
        pos += 1;
        let section_len = read_uleb128(wasm_bytes, &mut pos)? as usize;
        let section_end = pos
            .checked_add(section_len)
            .ok_or_else(|| "WASM section length overflow".to_string())?;
        if section_end > wasm_bytes.len() {
            return Err("truncated WASM section".to_string());
        }
        if section_id == 0 {
            let mut inner = pos;
            let name_len = read_uleb128(wasm_bytes, &mut inner)? as usize;
            let name_end = inner
                .checked_add(name_len)
                .ok_or_else(|| "WASM custom section name overflow".to_string())?;
            if name_end > section_end {
                return Err("truncated WASM custom section name".to_string());
            }
            if let Ok(name) = std::str::from_utf8(&wasm_bytes[inner..name_end])
                && name == WASM_DESCRIPTOR_SECTION
            {
                let payload = &wasm_bytes[name_end..section_end];
                if payload.len() > MAX_DESCRIPTOR_BYTES {
                    return Err(format!(
                        "WASM custom section '{WASM_DESCRIPTOR_SECTION}' exceeds {MAX_DESCRIPTOR_BYTES} bytes"
                    ));
                }
                return parse_descriptor_json(fallback_id, payload);
            }
        }
        pos = section_end;
    }
    Err(format!(
        "WASM plugin missing required custom section '{WASM_DESCRIPTOR_SECTION}'"
    ))
}

fn parse_descriptor_json(
    fallback_id: &str,
    raw: &[u8],
) -> Result<WasmPluginDescriptor, String> {
    let parsed: RawDescriptor = serde_json::from_slice(raw)
        .map_err(|e| format!("invalid JSON in '{WASM_DESCRIPTOR_SECTION}': {e}"))?;
    if parsed.abi_version != SUPPORTED_ABI_VERSION {
        return Err(format!(
            "unsupported WASM plugin ABI version {} in '{WASM_DESCRIPTOR_SECTION}' (expected {SUPPORTED_ABI_VERSION})",
            parsed.abi_version
        ));
    }
    Ok(WasmPluginDescriptor {
        abi_version: parsed.abi_version,
        id: if parsed.id.is_empty() {
            fallback_id.to_string()
        } else {
            parsed.id
        },
        name: if parsed.name.is_empty() {
            fallback_id.to_string()
        } else {
            parsed.name
        },
        description: parsed.description,
        input_exts: parsed
            .input_exts
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect(),
        output_ext: parsed.output_ext,
        params: parsed.params,
    })
}

#[derive(Clone)]
struct KvEntry {
    version: u64,
    value: Vec<u8>,
}

/// Plugin-scoped bounded concurrent opaque KV cache shared across all pooled WASM instances.
///
/// The host treats keys and values purely as bounded opaque byte slices and never interprets
/// plugin-specific semantics.
#[derive(Default)]
pub(crate) struct PluginKvCache {
    next_ver: AtomicU64,
    entries: RwLock<HashMap<Vec<u8>, KvEntry>>,
}

impl PluginKvCache {
    pub fn new() -> Self {
        Self {
            next_ver: AtomicU64::new(1),
            entries: RwLock::new(HashMap::new()),
        }
    }

    pub fn get(&self, key: &[u8]) -> Option<(u64, Vec<u8>)> {
        if key.is_empty() || key.len() > MAX_KV_KEY_BYTES {
            return None;
        }
        let guard = self.entries.read();
        guard.get(key).map(|e| (e.version, e.value.clone()))
    }

    /// Compare-and-swap (or unconditional upsert when `expected_ver < 0`).
    ///
    /// - `expected_ver < 0`: unconditional upsert.
    /// - `expected_ver == 0`: insert only if absent.
    /// - `expected_ver > 0`: update only if existing version equals `expected_ver`.
    ///
    /// Returns the new positive version on success, `0` on CAS mismatch, or `< 0` on invalid args.
    pub fn cas(&self, key: &[u8], expected_ver: i64, value: &[u8]) -> i64 {
        if key.is_empty() || key.len() > MAX_KV_KEY_BYTES || value.len() > MAX_KV_VAL_BYTES {
            return -2;
        }
        let mut guard = self.entries.write();
        if expected_ver >= 0 {
            let cur_ver = guard.get(key).map(|e| e.version).unwrap_or(0);
            if cur_ver != expected_ver as u64 {
                return 0;
            }
        }
        if !guard.contains_key(key) && guard.len() >= MAX_KV_ENTRIES {
            // Evict the oldest-version entry to keep memory strictly bounded.
            if let Some(oldest_k) = guard
                .iter()
                .min_by_key(|(_, e)| e.version)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_k);
            }
        }
        let new_ver = self.next_ver.fetch_add(1, Ordering::Relaxed).max(1);
        guard.insert(
            key.to_vec(),
            KvEntry {
                version: new_ver,
                value: value.to_vec(),
            },
        );
        new_ver as i64
    }
}

pub(crate) fn compute_module_hash(wasm_bytes: &[u8]) -> u64 {
    NodeKey::ROOT_SEED
        .derive(DOMAIN_WASM_MODULE)
        .derive_bytes(wasm_bytes)
        .as_u64()
}

pub(crate) fn compute_probe_state_hash(probe_state: &[u8]) -> u64 {
    if probe_state.is_empty() {
        0
    } else {
        NodeKey::ROOT_SEED
            .derive(DOMAIN_WASM_STATE)
            .derive_bytes(probe_state)
            .as_u64()
    }
}

/// Companion sibling dependency recorded during `anymount_probe` (including negative lookups
/// where `fingerprint == None`), so creating/editing `.hcakey` invalidates cached probes cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmSiblingDep {
    pub name: Arc<str>,
    pub fingerprint: Option<BlobFingerprint>,
}

/// Cached output of a successful `anymount_probe`.
#[derive(Debug, Clone)]
pub struct ProbeOutput {
    pub out_size: u64,
    pub probe_state: Bytes,
    pub probe_state_hash: u64,
    pub sibling_deps: Arc<[WasmSiblingDep]>,
    pub sibling_deps_tag: u64,
}

/// Outcome of `anymount_probe`, preserving recorded sibling dependencies even on decline (`-1`)
/// so creating a companion file (e.g. `.hcakey`) later invalidates negative cache entries too.
#[derive(Debug, Clone)]
pub enum ProbeOutcome {
    Accepted(ProbeOutput),
    Declined(Arc<[WasmSiblingDep]>),
}

pub(crate) fn validate_sibling_name(name: &str) -> Result<&str, &'static str> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err("invalid sibling filename");
    }
    Ok(name)
}

pub(crate) fn compute_sibling_deps_tag(deps: &[WasmSiblingDep]) -> u64 {
    if deps.is_empty() {
        return 0;
    }
    let mut key = NodeKey::ROOT_SEED.derive(DOMAIN_WASM_SIBLINGS);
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

struct CachedSiblingEntry {
    size: u64,
    plan: Option<BlobPlan>,
}

/// Transient per-call host context shared by both `wasmtime` and `wasmi` store states.
/// Always reset via [`Self::clear_transient`] before returning an instance to the pool.
#[derive(Default)]
pub(crate) struct HostCallState {
    pub source_plan: Option<BlobPlan>,
    pub source_size: u64,
    pub source_cookie: u64,
    pub upstream: Option<Arc<dyn FsNode>>,
    pub parent_dir: Option<VfsPath>,
    sibling_cache: BTreeMap<String, CachedSiblingEntry>,
    pub sibling_deps: Vec<WasmSiblingDep>,
    pub params: BTreeMap<String, String>,
    pub attrs: Option<NodeAttrs>,
    pub kv: Option<Arc<PluginKvCache>>,
    pub ctx: IoCtx,
    pub cancelled: bool,
    pub timed_out: bool,
}

impl HostCallState {
    pub fn clear_transient(&mut self) {
        self.source_plan = None;
        self.source_size = 0;
        self.source_cookie = 0;
        self.upstream = None;
        self.parent_dir = None;
        self.sibling_cache.clear();
        self.sibling_deps.clear();
        self.params.clear();
        self.attrs = None;
        self.kv = None;
        self.ctx = IoCtx::default();
        self.cancelled = false;
        self.timed_out = false;
    }

    pub fn get_attr(&self, key: &str) -> Option<&str> {
        let attrs = self.attrs.as_deref()?;
        attrs
            .binary_search_by(|(k, _)| k.as_ref().cmp(key))
            .ok()
            .map(|idx| attrs[idx].1.as_ref())
    }

    pub fn open_or_get_sibling(&mut self, raw_name: &str) -> Option<(u64, BlobPlan)> {
        if self.ctx.cancel.is_cancelled() {
            self.cancelled = true;
            return None;
        }
        let name = validate_sibling_name(raw_name).ok()?;
        if let Some(cached) = self.sibling_cache.get(name) {
            return cached.plan.clone().map(|p| (cached.size, p));
        }
        if self.sibling_cache.len() >= MAX_PROBE_SIBLINGS {
            return None;
        }
        let upstream = self.upstream.as_ref()?;
        let parent = self.parent_dir.as_ref()?;
        let target = parent.join_segment(name).ok()?;
        let res = match upstream.open_read(&self.ctx, target.as_ref()).try_into_ready() {
            Ok(r) => r,
            Err(fut) => futures_lite::future::block_on(fut),
        };
        match res {
            Ok((meta, plan)) => {
                let fp = meta.blob_fingerprint();
                let size = meta.blob_size().unwrap_or(0);
                if fp.is_some() && size <= MAX_SIBLING_READ_BYTES as u64 {
                    self.sibling_deps.push(WasmSiblingDep {
                        name: Arc::from(name),
                        fingerprint: fp,
                    });
                    self.sibling_cache.insert(
                        name.to_string(),
                        CachedSiblingEntry {
                            size,
                            plan: Some(plan.clone()),
                        },
                    );
                    Some((size, plan))
                } else {
                    self.sibling_deps.push(WasmSiblingDep {
                        name: Arc::from(name),
                        fingerprint: None,
                    });
                    self.sibling_cache.insert(
                        name.to_string(),
                        CachedSiblingEntry {
                            size: 0,
                            plan: None,
                        },
                    );
                    None
                }
            }
            Err(e) if e.kind() == VfsErrorKind::Cancelled => {
                self.cancelled = true;
                None
            }
            Err(_) => {
                self.sibling_deps.push(WasmSiblingDep {
                    name: Arc::from(name),
                    fingerprint: None,
                });
                self.sibling_cache.insert(
                    name.to_string(),
                    CachedSiblingEntry {
                        size: 0,
                        plan: None,
                    },
                );
                None
            }
        }
    }
}

pub(crate) fn read_plan_sync(
    plan: &BlobPlan,
    ctx: &IoCtx,
    offset: u64,
    len: usize,
) -> VfsResult<Bytes> {
    ctx.cancel.check()?;
    match BlobExecutor::read_owned(plan, ctx, offset, len).try_into_ready() {
        Ok(res) => res,
        Err(fut) => futures_lite::future::block_on(fut),
    }
}

/// Verifies every recorded sibling dependency against `upstream` using lightweight `lookup` calls.
pub(crate) async fn sibling_deps_valid(
    upstream: &Arc<dyn FsNode>,
    parent_dir: &VfsPath,
    deps: &[WasmSiblingDep],
    ctx: &IoCtx,
) -> VfsResult<bool> {
    if deps.is_empty() {
        return Ok(true);
    }
    for dep in deps {
        ctx.cancel.check()?;
        let Ok(target) = parent_dir.join_segment(&dep.name) else {
            return Ok(false);
        };
        let cur_fp = match upstream.lookup(ctx, target.as_ref()).await {
            Ok(meta) => meta.blob_fingerprint(),
            Err(e) if e.kind() == VfsErrorKind::Cancelled => return Err(e),
            Err(_) => None,
        };
        if cur_fp != dep.fingerprint {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn parent_dir_of(path: VfsPathRef<'_>) -> VfsPath {
    path.parent()
        .map(VfsPathRef::to_owned_path)
        .unwrap_or_else(VfsPath::root)
}
