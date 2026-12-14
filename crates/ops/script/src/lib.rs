//! QuickBMS-model cold-path sandboxed Rhai script archive format driver (`anymount-op-script`).
//!
//! Instead of running interpreted script code on every OS `ReadFile` / HTTP `GET` request,
//! [`ScriptFormat`] (used inside [`anymount_archive::UnpackNode`] or via the `unpack_script`
//! graph node) executes a sandboxed Rhai script **once** on the archive cold path
//! (offloaded via `blocking::unblock`, cached in a bounded `moka` W-TinyLFU TOC pool, and
//! validated against `(BlobFingerprint, script_hash)`).
//!
//! The script parses arbitrary proprietary binary headers / TOCs (including encrypted or
//! compressed headers via QuickBMS-style `mem_reader` `MEMORY_FILE`s and `anymount-encoding`
//! legacy codepages) and emits lightweight read recipes that materialize into native
//! `anymount-core` [`BlobPlan`]s (`subrange`, `XorRepeatingKeyKernel`, `FlateGatherTransform`,
//! `ExtentTable`, or `from_memory`), keeping the hot path 100% native zero-copy / SIMD.

use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use anymount_archive::{
    ArchiveEntryMeta, ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveToc, ArchiveTree,
    ArchiveTreeBuilder, BlobPlanReadSeek, FlateGatherTransform, FlateKind, READ_AHEAD_BYTES,
    decompress_flate_bytes,
};
pub use anymount_archive::DuplicateEntryPolicy;
use anymount_core::{
    BlobPlan, ExtentSegment, ExtentTable, InPlaceKernel, IoCtx, LogicalRange, MaybeAsync, NodeKey,
    ReadSpan, Timestamps, VfsError, VfsErrorKind, VfsPath, VfsResult, XorRepeatingKeyKernel,
};
use anymount_encoding::{ArchiveCodepage, CrossEntropyDetector, EncodingDetector};
use parking_lot::Mutex;
use rhai::{AST, Array, Blob, Dynamic, Engine, EvalAltResult, Scope};

const DEFAULT_MAX_SCRIPT_OPS: u64 = 5_000_000;
const MAX_COLD_READ_BYTES: usize = 64 * 1024 * 1024;
const MAX_TRANSFORM_ENTRY_BYTES: usize = 64 * 1024 * 1024;
const MAX_EMITTED_ENTRIES: usize = 500_000;

/// Composable native read recipe emitted by a cold-path script.
///
/// Materializes into a native `anymount_core::BlobPlan` on `open_read` with zero payload
/// copies during TOC parsing.
#[derive(Debug, Clone)]
struct ScriptPlanSpec {
    kind: PlanKind,
}

#[derive(Debug, Clone)]
enum PlanKind {
    Slice {
        offset: u64,
        len: u64,
    },
    Memory(Arc<[u8]>),
    Sparse {
        len: u64,
    },
    Flate {
        kind: FlateKind,
        compressed: Box<PlanKind>,
        compressed_len: u64,
        uncompressed_size: u64,
    },
    Xor {
        inner: Box<PlanKind>,
        key: Arc<[u8]>,
    },
    Extents {
        parts: Vec<PlanKind>,
        total_len: u64,
    },
}

impl PlanKind {
    fn logical_size(&self) -> u64 {
        match self {
            Self::Slice { len, .. } | Self::Sparse { len } => *len,
            Self::Memory(b) => b.len() as u64,
            Self::Flate {
                uncompressed_size, ..
            } => *uncompressed_size,
            Self::Xor { inner, .. } => inner.logical_size(),
            Self::Extents { total_len, .. } => *total_len,
        }
    }

    fn approx_bytes(&self) -> usize {
        match self {
            Self::Slice { .. } | Self::Sparse { .. } => 24,
            Self::Memory(b) => 24 + b.len(),
            Self::Flate { compressed, .. } => 40 + compressed.approx_bytes(),
            Self::Xor { inner, key } => 32 + key.len() + inner.approx_bytes(),
            Self::Extents { parts, .. } => {
                32 + parts.iter().map(Self::approx_bytes).sum::<usize>()
            }
        }
    }

    fn validate_bounds(&self, archive_size: u64) -> Result<(), String> {
        match self {
            Self::Slice { offset, len } => {
                let end = offset
                    .checked_add(*len)
                    .ok_or_else(|| "slice offset + len overflow".to_string())?;
                if end > archive_size {
                    return Err(format!(
                        "slice [{offset}..{end}) exceeds archive size {archive_size}"
                    ));
                }
                Ok(())
            }
            Self::Memory(_) | Self::Sparse { .. } => Ok(()),
            Self::Flate {
                compressed,
                compressed_len,
                uncompressed_size,
                ..
            } => {
                if *compressed_len as usize > MAX_TRANSFORM_ENTRY_BYTES
                    || *uncompressed_size as usize > MAX_TRANSFORM_ENTRY_BYTES
                {
                    return Err(format!(
                        "compressed/uncompressed size ({compressed_len}/{uncompressed_size}) exceeds {} byte safety cap",
                        MAX_TRANSFORM_ENTRY_BYTES
                    ));
                }
                compressed.validate_bounds(archive_size)
            }
            Self::Xor { inner, key } => {
                if key.is_empty() {
                    return Err("XOR key must not be empty".to_string());
                }
                inner.validate_bounds(archive_size)
            }
            Self::Extents { parts, .. } => {
                for p in parts {
                    p.validate_bounds(archive_size)?;
                }
                Ok(())
            }
        }
    }

    fn materialize(&self, archive_plan: &BlobPlan) -> VfsResult<BlobPlan> {
        match self {
            Self::Slice { offset, len } => {
                archive_plan.subrange(LogicalRange::exact(*offset, *len))
            }
            Self::Memory(bytes) => Ok(BlobPlan::from_memory(Arc::clone(bytes))),
            Self::Sparse { len } => {
                let table = ExtentTable::try_new(vec![ExtentSegment {
                    len: *len,
                    source: None,
                }])?;
                Ok(BlobPlan::from_extents(table))
            }
            Self::Flate {
                kind,
                compressed,
                compressed_len,
                uncompressed_size,
            } => {
                let upstream_plan = compressed.materialize(archive_plan)?;
                Ok(BlobPlan::from_transform(
                    Arc::from([Arc::new(upstream_plan)]),
                    Arc::new(FlateGatherTransform {
                        kind: *kind,
                        compressed_span: ReadSpan {
                            offset: 0,
                            len: *compressed_len,
                        },
                        uncompressed_size: *uncompressed_size,
                        max_gather_bytes: MAX_TRANSFORM_ENTRY_BYTES,
                    }),
                ))
            }
            Self::Xor { inner, key } => {
                let base = inner.materialize(archive_plan)?;
                let kernel = Arc::new(XorRepeatingKeyKernel::try_new(Arc::clone(key))?);
                Ok(base.with_kernel(kernel))
            }
            Self::Extents { parts, .. } => {
                let mut segments = Vec::with_capacity(parts.len());
                for part in parts {
                    match part {
                        Self::Sparse { len } => {
                            segments.push(ExtentSegment {
                                len: *len,
                                source: None,
                            });
                        }
                        other => {
                            let len = other.logical_size();
                            let sub = other.materialize(archive_plan)?;
                            segments.push(ExtentSegment {
                                len,
                                source: Some(Arc::new(sub)),
                            });
                        }
                    }
                }
                let table = ExtentTable::try_new(segments)?;
                Ok(BlobPlan::from_extents(table))
            }
        }
    }
}

// ============================================================================
// BinaryReader (QuickBMS cursor + MEMORY_FILE backed by BlobPlanReadSeek)
// ============================================================================

enum ReaderSource {
    Archive {
        reader: BlobPlanReadSeek,
        size: u64,
    },
    Memory(Arc<[u8]>),
}

struct ReaderInner {
    source: ReaderSource,
    pos: u64,
    big_endian: bool,
}

impl ReaderInner {
    fn len(&self) -> u64 {
        match &self.source {
            ReaderSource::Archive { size, .. } => *size,
            ReaderSource::Memory(b) => b.len() as u64,
        }
    }

    fn read_exact_at(&mut self, offset: u64, dst: &mut [u8]) -> Result<(), Box<EvalAltResult>> {
        let total_len = self.len();
        let end = offset
            .checked_add(dst.len() as u64)
            .ok_or_else(|| err_rt("read offset + len overflow"))?;
        if end > total_len {
            return Err(err_rt(format!(
                "unexpected EOF: read [{offset}..{end}) beyond length {total_len}"
            )));
        }
        if dst.is_empty() {
            return Ok(());
        }

        match &mut self.source {
            ReaderSource::Memory(bytes) => {
                let s = offset as usize;
                dst.copy_from_slice(&bytes[s..s + dst.len()]);
                Ok(())
            }
            ReaderSource::Archive { reader, .. } => {
                reader
                    .seek(SeekFrom::Start(offset))
                    .map_err(|e| err_rt(format!("archive seek error at {offset}: {e}")))?;
                reader
                    .read_exact(dst)
                    .map_err(|e| err_rt(format!("archive read error at {offset}: {e}")))
            }
        }
    }

    fn read_exact_cursor(&mut self, dst: &mut [u8]) -> Result<(), Box<EvalAltResult>> {
        let pos = self.pos;
        self.read_exact_at(pos, dst)?;
        self.pos += dst.len() as u64;
        Ok(())
    }

    fn read_cstring_bytes(&mut self) -> Result<Vec<u8>, Box<EvalAltResult>> {
        let mut out = Vec::with_capacity(64);
        let mut byte = [0u8; 1];
        let limit = 64 * 1024;
        while self.pos < self.len() {
            self.read_exact_cursor(&mut byte)?;
            if byte[0] == 0 {
                return Ok(out);
            }
            if out.len() >= limit {
                return Err(err_rt("cstring exceeded 64 KiB safety limit without NUL"));
            }
            out.push(byte[0]);
        }
        Ok(out)
    }

    fn find_pattern(&mut self, needle: &[u8]) -> Result<i64, Box<EvalAltResult>> {
        if needle.is_empty() {
            return Ok(self.pos as i64);
        }
        let total = self.len();
        if needle.len() as u64 > total.saturating_sub(self.pos) {
            return Ok(-1);
        }
        let chunk_size = READ_AHEAD_BYTES.max(needle.len() * 2);
        let overlap = needle.len() - 1;
        let mut scan_off = self.pos;
        let mut buf = Vec::new();
        while scan_off < total {
            let to_read = (total - scan_off).min(chunk_size as u64) as usize;
            buf.resize(to_read, 0);
            self.read_exact_at(scan_off, &mut buf)?;
            if let Some(rel) = buf.windows(needle.len()).position(|w| w == needle) {
                return Ok((scan_off + rel as u64) as i64);
            }
            if scan_off + to_read as u64 >= total {
                break;
            }
            scan_off += (to_read - overlap) as u64;
        }
        Ok(-1)
    }
}

/// Binary stream cursor exposed to Rhai unpacker scripts (both for the archive file and for
/// QuickBMS-style `MEMORY_FILE` buffers created via `mem_reader(blob)`).
#[derive(Clone)]
struct BinaryReader {
    inner: Arc<Mutex<ReaderInner>>,
}

impl fmt::Debug for BinaryReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let g = self.inner.lock();
        f.debug_struct("BinaryReader")
            .field("pos", &g.pos)
            .field("len", &g.len())
            .field("big_endian", &g.big_endian)
            .finish()
    }
}

impl BinaryReader {
    fn from_archive(plan: BlobPlan, ctx: IoCtx, size: u64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ReaderInner {
                source: ReaderSource::Archive {
                    reader: BlobPlanReadSeek::new(plan, ctx, size),
                    size,
                },
                pos: 0,
                big_endian: false,
            })),
        }
    }

    fn from_memory(bytes: Vec<u8>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ReaderInner {
                source: ReaderSource::Memory(Arc::from(bytes)),
                pos: 0,
                big_endian: false,
            })),
        }
    }

    fn read_n_bytes(&self, n: i64) -> Result<Blob, Box<EvalAltResult>> {
        let len = check_non_neg_usize(n, "byte count")?;
        if len > MAX_COLD_READ_BYTES {
            return Err(err_rt(format!(
                "read of {len} bytes exceeds {MAX_COLD_READ_BYTES} byte cold-path cap"
            )));
        }
        let mut buf = vec![0u8; len];
        self.inner.lock().read_exact_cursor(&mut buf)?;
        Ok(buf)
    }

    fn read_n_bytes_at(&self, offset: i64, n: i64) -> Result<Blob, Box<EvalAltResult>> {
        let off = check_non_neg_u64(offset, "offset")?;
        let len = check_non_neg_usize(n, "byte count")?;
        if len > MAX_COLD_READ_BYTES {
            return Err(err_rt(format!(
                "read of {len} bytes exceeds {MAX_COLD_READ_BYTES} byte cold-path cap"
            )));
        }
        let mut buf = vec![0u8; len];
        self.inner.lock().read_exact_at(off, &mut buf)?;
        Ok(buf)
    }
}

// ============================================================================
// TOC structures & ArchiveToc implementation
// ============================================================================

#[derive(Debug)]
struct ScriptToc {
    tree: ArchiveTree,
    plans: Vec<PlanKind>,
    approx_bytes: usize,
}

impl ArchiveToc for ScriptToc {
    fn tree(&self) -> &ArchiveTree {
        &self.tree
    }

    fn approx_bytes(&self) -> usize {
        self.approx_bytes
    }

    fn open_entry(
        self: Arc<Self>,
        entry: &ArchiveEntryMeta,
        archive_plan: BlobPlan,
        _archive_size: u64,
        _ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<BlobPlan>> {
        let Some(plan_kind) = self.plans.get(entry.entry_id) else {
            return MaybeAsync::ready(Err(VfsError::not_found(format!(
                "script archive entry missing: {}",
                entry.path
            ))));
        };
        MaybeAsync::ready(plan_kind.materialize(&archive_plan))
    }
}

struct TocCollector {
    archive_size: u64,
    fallback_ts: Timestamps,
    builder: ArchiveTreeBuilder,
    plans: Vec<PlanKind>,
}

impl TocCollector {
    fn new(archive_size: u64, duplicate_policy: DuplicateEntryPolicy, fallback_ts: Timestamps) -> Self {
        Self {
            archive_size,
            fallback_ts,
            builder: ArchiveTreeBuilder::new(duplicate_policy),
            plans: Vec::new(),
        }
    }

    fn emit_dir(&mut self, raw_path: &str) -> Result<(), Box<EvalAltResult>> {
        self.builder
            .insert_dir(raw_path)
            .map_err(|e| err_rt(e.to_string()))
    }

    fn emit_file(&mut self, raw_path: &str, plan: PlanKind) -> Result<(), Box<EvalAltResult>> {
        if self.builder.entry_count() >= MAX_EMITTED_ENTRIES {
            return Err(err_rt(format!(
                "script emitted more than {MAX_EMITTED_ENTRIES} entries"
            )));
        }
        plan.validate_bounds(self.archive_size).map_err(err_rt)?;

        if raw_path.ends_with('/')
            || raw_path.ends_with('\\')
            || VfsPath::parse_win32(raw_path).is_ok_and(|p| p.is_root())
        {
            return Err(err_rt(format!(
                "file entry path '{raw_path}' must not be root or end with a slash"
            )));
        }
        let rec_idx = self.plans.len();
        let size = plan.logical_size();
        if self
            .builder
            .insert_file(raw_path, rec_idx, size, self.fallback_ts)
            .map_err(|e| err_rt(e.to_string()))?
            .is_some()
        {
            self.plans.push(plan);
        }
        Ok(())
    }

    fn finish(self) -> ScriptToc {
        let tree = self.builder.finish();
        let plan_bytes: usize = self.plans.iter().map(PlanKind::approx_bytes).sum();
        let approx_bytes = tree.approx_bytes() + plan_bytes;
        ScriptToc {
            tree,
            plans: self.plans,
            approx_bytes,
        }
    }
}

// ============================================================================
// Rhai Sandbox Engine & Host Function Registration
// ============================================================================

fn err_rt(msg: impl Into<String>) -> Box<EvalAltResult> {
    EvalAltResult::ErrorRuntime(Dynamic::from(msg.into()), rhai::Position::NONE).into()
}

fn check_non_neg_u64(v: i64, label: &str) -> Result<u64, Box<EvalAltResult>> {
    if v < 0 {
        return Err(err_rt(format!("{label} must be >= 0 (got {v})")));
    }
    Ok(v as u64)
}

fn check_non_neg_usize(v: i64, label: &str) -> Result<usize, Box<EvalAltResult>> {
    if v < 0 {
        return Err(err_rt(format!("{label} must be >= 0 (got {v})")));
    }
    usize::try_from(v).map_err(|_| err_rt(format!("{label} out of usize range: {v}")))
}

fn decode_hex_key(raw: &str) -> Result<Vec<u8>, Box<EvalAltResult>> {
    let cleaned: String = raw
        .trim()
        .strip_prefix("0x")
        .or_else(|| raw.trim().strip_prefix("0X"))
        .unwrap_or(raw.trim())
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Err(err_rt("hex key must not be empty"));
    }
    hex::decode(&cleaned).map_err(|e| err_rt(format!("invalid hex '{raw}': {e}")))
}

fn decode_bytes_with_encoding(raw: &[u8], encoding: &str) -> Result<String, Box<EvalAltResult>> {
    let cp = ArchiveCodepage::parse(encoding).map_err(|e| err_rt(e.to_string()))?;
    Ok(cp
        .decode_strict(raw)
        .unwrap_or_else(|| cp.decode_lossy(raw)))
}

fn trim_nul_suffix(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|&b| b == 0) {
        Some(idx) => &bytes[..idx],
        None => bytes,
    }
}

fn apply_xor_blob(mut blob: Blob, key: Vec<u8>) -> Result<Blob, Box<EvalAltResult>> {
    let kernel =
        XorRepeatingKeyKernel::try_new(Arc::from(key)).map_err(|e| err_rt(e.to_string()))?;
    kernel.apply(0, &mut blob);
    Ok(blob)
}

fn build_extents_kind(items: Array, fn_name: &str) -> Result<PlanKind, Box<EvalAltResult>> {
    let mut parts = Vec::with_capacity(items.len());
    let mut total_len = 0u64;
    for item in items {
        let spec = item
            .try_cast::<ScriptPlanSpec>()
            .ok_or_else(|| err_rt(format!("{fn_name} expects an array of Plan items")))?;
        total_len = total_len
            .checked_add(spec.kind.logical_size())
            .ok_or_else(|| err_rt(format!("{fn_name} total length overflow")))?;
        parts.push(spec.kind);
    }
    Ok(PlanKind::Extents { parts, total_len })
}

fn base_sandbox_engine(max_ops: u64) -> Engine {
    let mut engine = Engine::new();
    engine.set_max_operations(max_ops);
    engine.set_max_call_levels(32);
    engine.set_max_expr_depths(32, 32);
    engine.set_max_array_size(200_000);
    engine.set_max_string_size(16 * 1024 * 1024);
    engine.set_max_map_size(100_000);
    engine.on_print(|_| {});
    engine.on_debug(|_, _, _| {});
    engine
}

fn build_runtime_engine(
    max_ops: u64,
    ctx: IoCtx,
    collector: Arc<Mutex<TocCollector>>,
) -> Engine {
    let mut engine = base_sandbox_engine(max_ops);

    // Cooperative cancellation inside Rhai VM loop (every 4096 operations).
    let cancel = ctx.cancel.clone();
    engine.on_progress(move |ops| {
        if ops & 4095 == 0 && cancel.is_cancelled() {
            Some(Dynamic::from("CANCELLED"))
        } else {
            None
        }
    });

    // ---- BinaryReader type & methods ----
    engine.register_type_with_name::<BinaryReader>("BinaryReader");
    engine.register_fn("len", |r: &mut BinaryReader| -> i64 {
        r.inner.lock().len() as i64
    });
    engine.register_fn("pos", |r: &mut BinaryReader| -> i64 {
        r.inner.lock().pos as i64
    });
    engine.register_fn("remaining", |r: &mut BinaryReader| -> i64 {
        let g = r.inner.lock();
        g.len().saturating_sub(g.pos) as i64
    });
    engine.register_fn("eof", |r: &mut BinaryReader| -> bool {
        let g = r.inner.lock();
        g.pos >= g.len()
    });
    engine.register_fn("set_big_endian", |r: &mut BinaryReader, be: bool| {
        r.inner.lock().big_endian = be;
    });
    engine.register_fn("seek", |r: &mut BinaryReader, off: i64| -> Result<(), Box<EvalAltResult>> {
        let target = check_non_neg_u64(off, "seek offset")?;
        let mut g = r.inner.lock();
        if target > g.len() {
            return Err(err_rt(format!("seek {target} past EOF {}", g.len())));
        }
        g.pos = target;
        Ok(())
    });
    engine.register_fn(
        "seek_end",
        |r: &mut BinaryReader, back: i64| -> Result<(), Box<EvalAltResult>> {
            let delta = check_non_neg_u64(back, "seek_end distance")?;
            let mut g = r.inner.lock();
            let len = g.len();
            if delta > len {
                return Err(err_rt(format!("seek_end {delta} before start (len={len})")));
            }
            g.pos = len - delta;
            Ok(())
        },
    );
    engine.register_fn("skip", |r: &mut BinaryReader, delta: i64| -> Result<(), Box<EvalAltResult>> {
        let mut g = r.inner.lock();
        let next = if delta >= 0 {
            g.pos
                .checked_add(delta as u64)
                .ok_or_else(|| err_rt("skip overflow"))?
        } else {
            g.pos
                .checked_sub(delta.unsigned_abs())
                .ok_or_else(|| err_rt("skip underflow before 0"))?
        };
        if next > g.len() {
            return Err(err_rt(format!("skip to {next} past EOF {}", g.len())));
        }
        g.pos = next;
        Ok(())
    });
    engine.register_fn("align", |r: &mut BinaryReader, boundary: i64| -> Result<(), Box<EvalAltResult>> {
        let b = check_non_neg_u64(boundary, "align boundary")?;
        if b == 0 {
            return Err(err_rt("align boundary must be > 0"));
        }
        let mut g = r.inner.lock();
        let rem = g.pos % b;
        if rem != 0 {
            let next = g
                .pos
                .checked_add(b - rem)
                .ok_or_else(|| err_rt("align overflow"))?;
            if next > g.len() {
                return Err(err_rt(format!("align to {next} past EOF {}", g.len())));
            }
            g.pos = next;
        }
        Ok(())
    });

    // Integer readers (explicit LE/BE + current-endianness shorthands)
    engine.register_fn("u8", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 1];
        r.inner.lock().read_exact_cursor(&mut b)?;
        Ok(b[0] as i64)
    });
    engine.register_fn("u16_le", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 2];
        r.inner.lock().read_exact_cursor(&mut b)?;
        Ok(u16::from_le_bytes(b) as i64)
    });
    engine.register_fn("u16_be", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 2];
        r.inner.lock().read_exact_cursor(&mut b)?;
        Ok(u16::from_be_bytes(b) as i64)
    });
    engine.register_fn("u16", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 2];
        let mut g = r.inner.lock();
        g.read_exact_cursor(&mut b)?;
        Ok(if g.big_endian {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        } as i64)
    });
    engine.register_fn("i16_le", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 2];
        r.inner.lock().read_exact_cursor(&mut b)?;
        Ok(i16::from_le_bytes(b) as i64)
    });
    engine.register_fn("i16_be", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 2];
        r.inner.lock().read_exact_cursor(&mut b)?;
        Ok(i16::from_be_bytes(b) as i64)
    });
    engine.register_fn("u32_le", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 4];
        r.inner.lock().read_exact_cursor(&mut b)?;
        Ok(u32::from_le_bytes(b) as i64)
    });
    engine.register_fn("u32_be", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 4];
        r.inner.lock().read_exact_cursor(&mut b)?;
        Ok(u32::from_be_bytes(b) as i64)
    });
    engine.register_fn("u32", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 4];
        let mut g = r.inner.lock();
        g.read_exact_cursor(&mut b)?;
        Ok(if g.big_endian {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        } as i64)
    });
    engine.register_fn("i32_le", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 4];
        r.inner.lock().read_exact_cursor(&mut b)?;
        Ok(i32::from_le_bytes(b) as i64)
    });
    engine.register_fn("i32_be", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 4];
        r.inner.lock().read_exact_cursor(&mut b)?;
        Ok(i32::from_be_bytes(b) as i64)
    });
    engine.register_fn("i32", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 4];
        let mut g = r.inner.lock();
        g.read_exact_cursor(&mut b)?;
        Ok(if g.big_endian {
            i32::from_be_bytes(b)
        } else {
            i32::from_le_bytes(b)
        } as i64)
    });
    engine.register_fn("u64_le", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 8];
        r.inner.lock().read_exact_cursor(&mut b)?;
        let v = u64::from_le_bytes(b);
        i64::try_from(v).map_err(|_| err_rt(format!("u64_le value {v} exceeds i64::MAX")))
    });
    engine.register_fn("u64_be", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 8];
        r.inner.lock().read_exact_cursor(&mut b)?;
        let v = u64::from_be_bytes(b);
        i64::try_from(v).map_err(|_| err_rt(format!("u64_be value {v} exceeds i64::MAX")))
    });
    engine.register_fn("u64", |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
        let mut b = [0u8; 8];
        let mut g = r.inner.lock();
        g.read_exact_cursor(&mut b)?;
        let v = if g.big_endian {
            u64::from_be_bytes(b)
        } else {
            u64::from_le_bytes(b)
        };
        i64::try_from(v).map_err(|_| err_rt(format!("u64 value {v} exceeds i64::MAX")))
    });

    // Bytes, magic assertions (QuickBMS `idstring`), search (QuickBMS `findloc`), & encoding strings
    engine.register_fn("bytes", |r: &mut BinaryReader, n: i64| -> Result<Blob, Box<EvalAltResult>> {
        r.read_n_bytes(n)
    });
    engine.register_fn(
        "bytes_at",
        |r: &mut BinaryReader, offset: i64, n: i64| -> Result<Blob, Box<EvalAltResult>> {
            r.read_n_bytes_at(offset, n)
        },
    );
    engine.register_fn(
        "assert_magic",
        |r: &mut BinaryReader, expected: &str| -> Result<(), Box<EvalAltResult>> {
            let want = expected.as_bytes();
            let got = r.read_n_bytes(want.len() as i64)?;
            if got.as_slice() != want {
                return Err(err_rt(format!(
                    "magic mismatch: expected {:?}, got {:?}",
                    expected,
                    String::from_utf8_lossy(&got)
                )));
            }
            Ok(())
        },
    );
    engine.register_fn(
        "assert_magic_bytes",
        |r: &mut BinaryReader, expected: Blob| -> Result<(), Box<EvalAltResult>> {
            let got = r.read_n_bytes(expected.len() as i64)?;
            if got != expected {
                return Err(err_rt(format!(
                    "magic bytes mismatch: expected {}, got {}",
                    hex::encode(&expected),
                    hex::encode(&got)
                )));
            }
            Ok(())
        },
    );
    engine.register_fn("find", |r: &mut BinaryReader, pat: &str| -> Result<i64, Box<EvalAltResult>> {
        r.inner.lock().find_pattern(pat.as_bytes())
    });
    engine.register_fn(
        "find_bytes",
        |r: &mut BinaryReader, pat: Blob| -> Result<i64, Box<EvalAltResult>> {
            r.inner.lock().find_pattern(&pat)
        },
    );
    engine.register_fn(
        "string",
        |r: &mut BinaryReader, n: i64| -> Result<String, Box<EvalAltResult>> {
            let raw = r.read_n_bytes(n)?;
            Ok(String::from_utf8_lossy(trim_nul_suffix(&raw)).into_owned())
        },
    );
    engine.register_fn(
        "string",
        |r: &mut BinaryReader, n: i64, encoding: &str| -> Result<String, Box<EvalAltResult>> {
            let raw = r.read_n_bytes(n)?;
            decode_bytes_with_encoding(trim_nul_suffix(&raw), encoding)
        },
    );
    engine.register_fn("cstring", |r: &mut BinaryReader| -> Result<String, Box<EvalAltResult>> {
        let raw = r.inner.lock().read_cstring_bytes()?;
        Ok(String::from_utf8_lossy(&raw).into_owned())
    });
    engine.register_fn(
        "cstring",
        |r: &mut BinaryReader, encoding: &str| -> Result<String, Box<EvalAltResult>> {
            let raw = r.inner.lock().read_cstring_bytes()?;
            decode_bytes_with_encoding(&raw, encoding)
        },
    );

    // ---- MEMORY_FILE, crypto/codec, & encoding detection helpers ----
    engine.register_fn("mem_reader", |blob: Blob| -> BinaryReader {
        BinaryReader::from_memory(blob)
    });
    engine.register_fn("from_hex", |raw: &str| -> Result<Blob, Box<EvalAltResult>> {
        decode_hex_key(raw)
    });
    engine.register_fn("to_blob", |s: &str| -> Blob { s.as_bytes().to_vec() });
    engine.register_fn("crc32", |blob: Blob| -> i64 {
        crc32fast::hash(&blob) as i64
    });
    engine.register_fn(
        "xor_bytes",
        |blob: Blob, key_hex: &str| -> Result<Blob, Box<EvalAltResult>> {
            apply_xor_blob(blob, decode_hex_key(key_hex)?)
        },
    );
    engine.register_fn(
        "xor_bytes_raw",
        |blob: Blob, key: Blob| -> Result<Blob, Box<EvalAltResult>> { apply_xor_blob(blob, key) },
    );
    engine.register_fn(
        "inflate_bytes",
        |blob: Blob| -> Result<Blob, Box<EvalAltResult>> {
            decompress_flate_bytes(FlateKind::RawDeflate, &blob, MAX_COLD_READ_BYTES)
                .map_err(|e| err_rt(e.to_string()))
        },
    );
    engine.register_fn(
        "zlib_bytes",
        |blob: Blob| -> Result<Blob, Box<EvalAltResult>> {
            decompress_flate_bytes(FlateKind::Zlib, &blob, MAX_COLD_READ_BYTES)
                .map_err(|e| err_rt(e.to_string()))
        },
    );
    engine.register_fn(
        "decode_bytes",
        |blob: Blob, encoding: &str| -> Result<String, Box<EvalAltResult>> {
            decode_bytes_with_encoding(trim_nul_suffix(&blob), encoding)
        },
    );
    engine.register_fn(
        "detect_encoding",
        |samples: Array| -> Result<String, Box<EvalAltResult>> {
            let mut owned: Vec<Vec<u8>> = Vec::with_capacity(samples.len());
            for item in samples {
                let b = item
                    .try_cast::<Blob>()
                    .ok_or_else(|| err_rt("detect_encoding expects an array of byte Blobs"))?;
                owned.push(b);
            }
            let refs: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
            let cp = CrossEntropyDetector.detect(&refs);
            Ok(cp.canonical_name().to_string())
        },
    );

    // ---- Composable ScriptPlanSpec builder ----
    engine.register_type_with_name::<ScriptPlanSpec>("Plan");
    engine.register_fn(
        "plan_slice",
        |offset: i64, len: i64| -> Result<ScriptPlanSpec, Box<EvalAltResult>> {
            Ok(ScriptPlanSpec {
                kind: PlanKind::Slice {
                    offset: check_non_neg_u64(offset, "slice offset")?,
                    len: check_non_neg_u64(len, "slice len")?,
                },
            })
        },
    );
    engine.register_fn(
        "plan_sparse",
        |len: i64| -> Result<ScriptPlanSpec, Box<EvalAltResult>> {
            Ok(ScriptPlanSpec {
                kind: PlanKind::Sparse {
                    len: check_non_neg_u64(len, "sparse len")?,
                },
            })
        },
    );
    engine.register_fn("plan_memory", |blob: Blob| -> ScriptPlanSpec {
        ScriptPlanSpec {
            kind: PlanKind::Memory(Arc::from(blob)),
        }
    });
    engine.register_fn(
        "plan_deflate",
        |offset: i64, zsize: i64, size: i64| -> Result<ScriptPlanSpec, Box<EvalAltResult>> {
            let off = check_non_neg_u64(offset, "deflate offset")?;
            let z = check_non_neg_u64(zsize, "deflate zsize")?;
            let s = check_non_neg_u64(size, "deflate size")?;
            Ok(ScriptPlanSpec {
                kind: PlanKind::Flate {
                    kind: FlateKind::RawDeflate,
                    compressed: Box::new(PlanKind::Slice { offset: off, len: z }),
                    compressed_len: z,
                    uncompressed_size: s,
                },
            })
        },
    );
    engine.register_fn(
        "plan_zlib",
        |offset: i64, zsize: i64, size: i64| -> Result<ScriptPlanSpec, Box<EvalAltResult>> {
            let off = check_non_neg_u64(offset, "zlib offset")?;
            let z = check_non_neg_u64(zsize, "zlib zsize")?;
            let s = check_non_neg_u64(size, "zlib size")?;
            Ok(ScriptPlanSpec {
                kind: PlanKind::Flate {
                    kind: FlateKind::Zlib,
                    compressed: Box::new(PlanKind::Slice { offset: off, len: z }),
                    compressed_len: z,
                    uncompressed_size: s,
                },
            })
        },
    );
    engine.register_fn(
        "plan_extents",
        |items: Array| -> Result<ScriptPlanSpec, Box<EvalAltResult>> {
            Ok(ScriptPlanSpec {
                kind: build_extents_kind(items, "plan_extents")?,
            })
        },
    );
    engine.register_fn(
        "xor_hex",
        |plan: ScriptPlanSpec, key_hex: &str| -> Result<ScriptPlanSpec, Box<EvalAltResult>> {
            let key = decode_hex_key(key_hex)?;
            Ok(ScriptPlanSpec {
                kind: PlanKind::Xor {
                    inner: Box::new(plan.kind),
                    key: Arc::from(key),
                },
            })
        },
    );
    engine.register_fn(
        "xor_bytes",
        |plan: ScriptPlanSpec, key: Blob| -> Result<ScriptPlanSpec, Box<EvalAltResult>> {
            if key.is_empty() {
                return Err(err_rt("XOR key must not be empty"));
            }
            Ok(ScriptPlanSpec {
                kind: PlanKind::Xor {
                    inner: Box::new(plan.kind),
                    key: Arc::from(key),
                },
            })
        },
    );
    engine.register_fn(
        "deflate",
        |plan: ScriptPlanSpec, uncompressed_size: i64| -> Result<ScriptPlanSpec, Box<EvalAltResult>> {
            let compressed_len = plan.kind.logical_size();
            let size = check_non_neg_u64(uncompressed_size, "uncompressed size")?;
            Ok(ScriptPlanSpec {
                kind: PlanKind::Flate {
                    kind: FlateKind::RawDeflate,
                    compressed: Box::new(plan.kind),
                    compressed_len,
                    uncompressed_size: size,
                },
            })
        },
    );
    engine.register_fn(
        "zlib",
        |plan: ScriptPlanSpec, uncompressed_size: i64| -> Result<ScriptPlanSpec, Box<EvalAltResult>> {
            let compressed_len = plan.kind.logical_size();
            let size = check_non_neg_u64(uncompressed_size, "uncompressed size")?;
            Ok(ScriptPlanSpec {
                kind: PlanKind::Flate {
                    kind: FlateKind::Zlib,
                    compressed: Box::new(plan.kind),
                    compressed_len,
                    uncompressed_size: size,
                },
            })
        },
    );

    // ---- Entry emission functions (QuickBMS `log` / `clog` / `append` equivalents!) ----
    {
        let c = Arc::clone(&collector);
        engine.register_fn(
            "emit",
            move |path: &str, plan: ScriptPlanSpec| -> Result<(), Box<EvalAltResult>> {
                c.lock().emit_file(path, plan.kind)
            },
        );
    }
    {
        let c = Arc::clone(&collector);
        engine.register_fn(
            "emit_dir",
            move |path: &str| -> Result<(), Box<EvalAltResult>> { c.lock().emit_dir(path) },
        );
    }
    {
        let c = Arc::clone(&collector);
        engine.register_fn(
            "emit_slice",
            move |path: &str, offset: i64, len: i64| -> Result<(), Box<EvalAltResult>> {
                let off = check_non_neg_u64(offset, "offset")?;
                let l = check_non_neg_u64(len, "len")?;
                c.lock().emit_file(path, PlanKind::Slice { offset: off, len: l })
            },
        );
    }
    {
        let c = Arc::clone(&collector);
        engine.register_fn(
            "emit_xor_slice",
            move |path: &str, offset: i64, len: i64, key_hex: &str| -> Result<(), Box<EvalAltResult>> {
                let off = check_non_neg_u64(offset, "offset")?;
                let l = check_non_neg_u64(len, "len")?;
                let key = decode_hex_key(key_hex)?;
                c.lock().emit_file(
                    path,
                    PlanKind::Xor {
                        inner: Box::new(PlanKind::Slice { offset: off, len: l }),
                        key: Arc::from(key),
                    },
                )
            },
        );
    }
    {
        let c = Arc::clone(&collector);
        engine.register_fn(
            "emit_deflate",
            move |path: &str, offset: i64, zsize: i64, size: i64| -> Result<(), Box<EvalAltResult>> {
                let off = check_non_neg_u64(offset, "offset")?;
                let z = check_non_neg_u64(zsize, "zsize")?;
                let s = check_non_neg_u64(size, "size")?;
                c.lock().emit_file(
                    path,
                    PlanKind::Flate {
                        kind: FlateKind::RawDeflate,
                        compressed: Box::new(PlanKind::Slice { offset: off, len: z }),
                        compressed_len: z,
                        uncompressed_size: s,
                    },
                )
            },
        );
    }
    {
        let c = Arc::clone(&collector);
        engine.register_fn(
            "emit_zlib",
            move |path: &str, offset: i64, zsize: i64, size: i64| -> Result<(), Box<EvalAltResult>> {
                let off = check_non_neg_u64(offset, "offset")?;
                let z = check_non_neg_u64(zsize, "zsize")?;
                let s = check_non_neg_u64(size, "size")?;
                c.lock().emit_file(
                    path,
                    PlanKind::Flate {
                        kind: FlateKind::Zlib,
                        compressed: Box::new(PlanKind::Slice { offset: off, len: z }),
                        compressed_len: z,
                        uncompressed_size: s,
                    },
                )
            },
        );
    }
    {
        let c = Arc::clone(&collector);
        engine.register_fn(
            "emit_memory",
            move |path: &str, blob: Blob| -> Result<(), Box<EvalAltResult>> {
                c.lock().emit_file(path, PlanKind::Memory(Arc::from(blob)))
            },
        );
    }
    {
        let c = Arc::clone(&collector);
        engine.register_fn(
            "emit_extents",
            move |path: &str, items: Array| -> Result<(), Box<EvalAltResult>> {
                let kind = build_extents_kind(items, "emit_extents")?;
                c.lock().emit_file(path, kind)
            },
        );
    }

    engine
}

// ============================================================================
// ScriptFormat (`ArchiveFormat`) & Graph Binding (`type = "unpack_script"`)
// ============================================================================

/// Pluggable QuickBMS-model Rhai script [`ArchiveFormat`] driver.
///
/// Can either be instantiated via the `type = "unpack_script"` graph node or registered
/// directly into an [`anymount_archive::ArchiveRegistry`] alongside ZIP/7z/RAR so custom binary
/// containers can even unpack recursively inside standard archives (e.g. `release.7z/data.mypak/`).
#[derive(Clone)]
pub struct ScriptFormat {
    id: String,
    suffix: String,
    ast: Arc<AST>,
    script_hash: u64,
    max_ops: u64,
}

impl fmt::Debug for ScriptFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptFormat")
            .field("id", &self.id)
            .field("suffix", &self.suffix)
            .field("script_hash", &self.script_hash)
            .field("max_ops", &self.max_ops)
            .finish()
    }
}

impl ScriptFormat {
    pub fn try_new(
        id: impl Into<String>,
        suffix: impl Into<String>,
        script_source: &str,
    ) -> VfsResult<Self> {
        let max_ops = DEFAULT_MAX_SCRIPT_OPS;
        let compiler = base_sandbox_engine(max_ops);
        let ast = compiler.compile(script_source).map_err(|e| {
            VfsError::new(
                VfsErrorKind::InvalidPath,
                format!("failed to compile unpack_script Rhai AST: {e}"),
            )
        })?;
        let script_hash = NodeKey::ROOT_SEED
            .derive_bytes(script_source.as_bytes())
            .as_u64();
        Ok(Self {
            id: id.into(),
            suffix: suffix.into(),
            ast: Arc::new(ast),
            script_hash,
            max_ops,
        })
    }

    pub fn with_max_ops(mut self, max_ops: u64) -> Self {
        self.max_ops = max_ops.max(1_000);
        self
    }
}

impl ArchiveFormat for ScriptFormat {
    fn id(&self) -> &str {
        &self.id
    }

    fn default_suffixes(&self) -> Vec<String> {
        vec![self.suffix.clone()]
    }

    fn matches_magic(&self, _header: &[u8]) -> bool {
        false
    }

    fn options_tag(&self, opts: &ArchiveParseOpts) -> u64 {
        NodeKey::ROOT_SEED
            .derive_bytes(self.id.as_bytes())
            .derive(self.script_hash)
            .derive(opts.duplicate_policy.as_u64())
            .as_u64()
    }

    fn parse_toc(
        &self,
        input: ArchiveInput,
        opts: &ArchiveParseOpts,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Arc<dyn ArchiveToc>>> {
        let ast = Arc::clone(&self.ast);
        let max_ops = self.max_ops;
        let dup = opts.duplicate_policy;
        let ctx = ctx.clone();
        let archive_name = input.name.to_string();
        let archive_size = input.size;
        let plan = input.plan;
        let fallback_ts = input.timestamps;

        MaybeAsync::pending(async move {
            let toc = blocking::unblock(move || -> VfsResult<ScriptToc> {
                ctx.cancel.check()?;
                let collector = Arc::new(Mutex::new(TocCollector::new(
                    archive_size,
                    dup,
                    fallback_ts,
                )));
                let engine = build_runtime_engine(max_ops, ctx.clone(), Arc::clone(&collector));
                let reader = BinaryReader::from_archive(plan, ctx.clone(), archive_size);
                let mut scope = Scope::new();
                scope.push("r", reader);
                scope.push_constant("archive_name", archive_name);
                scope.push_constant("archive_size", archive_size as i64);

                if let Err(err) = engine.run_ast_with_scope(&mut scope, &ast) {
                    if ctx.cancel.is_cancelled() {
                        return Err(VfsError::cancelled());
                    }
                    return Err(match err.as_ref() {
                        EvalAltResult::ErrorTooManyOperations(_) => VfsError::corrupt_archive(
                            format!(
                                "unpack_script exceeded max_ops ({max_ops}): possible infinite loop"
                            ),
                        ),
                        EvalAltResult::ErrorTerminated(val, _) if val.to_string() == "CANCELLED" => {
                            VfsError::cancelled()
                        }
                        other => VfsError::corrupt_archive(format!(
                            "unpack_script execution error: {other}"
                        )),
                    });
                }

                drop(scope);
                drop(engine);

                let inner = Arc::try_unwrap(collector)
                    .map_err(|_| {
                        VfsError::new(
                            VfsErrorKind::Io,
                            "collector still referenced after script exit",
                        )
                    })?
                    .into_inner();
                Ok(inner.finish())
            })
            .await?;
            Ok(Arc::new(toc) as Arc<dyn ArchiveToc>)
        })
    }
}

#[cfg(feature = "graph")]
mod graph_binding {
    use std::path::PathBuf;

    use anymount_archive::{ArchivePool, DEFAULT_TOC_BUDGET, UnpackNode};
    use anymount_core::FsNode;
    use anymount_graph::{
        BuildCtx, GraphError, GraphRegistry, NodeFactory, NodeWiring, deserialize_params,
        parse_byte_size, scope_tag_for, toml,
    };
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct UnpackScriptParams {
        input: String,
        suffix: String,
        #[serde(default)]
        match_case: bool,
        #[serde(default)]
        script: Option<String>,
        #[serde(default)]
        script_file: Option<PathBuf>,
        #[serde(default)]
        toc_budget: Option<String>,
        #[serde(default)]
        max_ops: Option<u64>,
        #[serde(default)]
        duplicate_entry: DuplicateEntryPolicy,
    }

    fn resolve_script_source(id: &str, p: &UnpackScriptParams) -> Result<String, GraphError> {
        match (&p.script, &p.script_file) {
            (Some(src), None) => Ok(src.clone()),
            (None, Some(path)) => std::fs::read_to_string(path).map_err(|e| {
                GraphError::InvalidParam {
                    id: id.to_string(),
                    detail: format!("failed to read script_file '{}': {e}", path.display()),
                }
            }),
            (Some(_), Some(_)) => Err(GraphError::InvalidParam {
                id: id.to_string(),
                detail: "unpack_script accepts either 'script' or 'script_file', not both"
                    .to_string(),
            }),
            (None, None) => Err(GraphError::InvalidParam {
                id: id.to_string(),
                detail: "unpack_script requires either 'script' (inline) or 'script_file'"
                    .to_string(),
            }),
        }
    }

    fn compile_params(
        id: &str,
        p: &UnpackScriptParams,
    ) -> Result<(ScriptFormat, usize), GraphError> {
        if p.suffix.is_empty() {
            return Err(GraphError::InvalidParam {
                id: id.to_string(),
                detail: "unpack_script.suffix must not be empty".to_string(),
            });
        }
        let budget = match &p.toc_budget {
            Some(s) => parse_byte_size(s).map_err(|detail| GraphError::InvalidParam {
                id: id.to_string(),
                detail,
            })? as usize,
            None => DEFAULT_TOC_BUDGET,
        };
        let src = resolve_script_source(id, p)?;
        let max_ops = p.max_ops.unwrap_or(DEFAULT_MAX_SCRIPT_OPS);
        let format = ScriptFormat::try_new("script", &p.suffix, &src)
            .map_err(|e| GraphError::InvalidParam {
                id: id.to_string(),
                detail: e.to_string(),
            })?
            .with_max_ops(max_ops);
        Ok((format, budget))
    }

    #[derive(Debug)]
    struct UnpackScriptFactory;

    impl NodeFactory for UnpackScriptFactory {
        fn kind(&self) -> &str {
            "unpack_script"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: UnpackScriptParams = deserialize_params(node_id, params)?;
            compile_params(node_id, &p)?;
            Ok(NodeWiring::single(p.input))
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: UnpackScriptParams = deserialize_params(ctx.node_id, params)?;
            let (format, budget) = compile_params(ctx.node_id, &p)?;
            let toc_pool = ctx
                .registry
                .get_or_init_arc(ctx.node_id, || ArchivePool::new(budget, 0));
            let node = UnpackNode::new(
                ctx.input(&p.input)?,
                vec![Arc::new(format) as Arc<dyn ArchiveFormat>],
                toc_pool,
                scope_tag_for(ctx.node_id),
            )
            .with_suffixes([p.suffix])
            .with_match_case(p.match_case)
            .with_duplicate_policy(p.duplicate_entry);
            Ok(Arc::new(node))
        }
    }

    /// Register the `"unpack_script"` (QuickBMS-model Rhai) operator factory into `registry`.
    pub fn register(registry: &mut GraphRegistry) {
        registry.register_node(UnpackScriptFactory);
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;
