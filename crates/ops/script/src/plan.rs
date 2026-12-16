//! Composable native `BlobPlan` recipes emitted by Rhai scripts, plus `ScriptToc` & `TocCollector`.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use anymount_archive::{
    ArchiveEntryMeta, ArchiveToc, ArchiveTree, ArchiveTreeBuilder, DecodedEntryCache,
    DuplicateEntryPolicy, FlateKind, FlateStreamReader, SeekIndexKey, SiblingBlob, SiblingDep,
    SiblingResolver,
};
use anymount_core::{
    BlobFingerprint, BlobPlan, Bytes, ExtentSegment, ExtentTable, IoCtx, LogicalRange, MaybeAsync,
    NodeAttrs, NodeKey, Timestamps, VfsError, VfsPath, VfsResult, XorRepeatingKeyKernel,
    node_attrs_from_pairs,
};
use rhai::{Array, EvalAltResult, Map};

use crate::rhai_api::{check_non_neg_u64, err_rt};

const MAX_EMITTED_ENTRIES: usize = 500_000;
const MAX_OPEN_SIBLINGS: usize = 64;

/// Composable native read recipe emitted by a cold-path script.
///
/// Materializes into a native `anymount_core::BlobPlan` on `open_read` with zero payload
/// copies during TOC parsing.
#[derive(Debug, Clone)]
pub(crate) struct ScriptPlanSpec {
    pub(crate) kind: PlanKind,
}

#[derive(Debug, Clone)]
pub(crate) enum PlanKind {
    Slice {
        /// `None` = primary archive blob; `Some(idx)` = companion sibling blob in `ScriptToc::sibling_plans`.
        source: Option<usize>,
        offset: u64,
        len: u64,
    },
    Memory(Bytes),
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

pub(crate) struct MaterializeCtx<'a> {
    pub(crate) archive_plan: &'a BlobPlan,
    pub(crate) sibling_plans: &'a HashMap<usize, BlobPlan>,
    pub(crate) decode_pool: &'a Arc<DecodedEntryCache>,
    pub(crate) fingerprint: BlobFingerprint,
    pub(crate) script_hash: u64,
    pub(crate) sibling_deps_tag: u64,
    pub(crate) entry_id: usize,
    pub(crate) flate_seq: u64,
}

impl PlanKind {
    pub(crate) fn flate_slice(
        kind: FlateKind,
        offset: i64,
        zsize: i64,
        size: i64,
    ) -> Result<Self, Box<EvalAltResult>> {
        let off = check_non_neg_u64(offset, "offset")?;
        let z = check_non_neg_u64(zsize, "zsize")?;
        let s = check_non_neg_u64(size, "size")?;
        Ok(Self::Flate {
            kind,
            compressed: Box::new(Self::Slice {
                source: None,
                offset: off,
                len: z,
            }),
            compressed_len: z,
            uncompressed_size: s,
        })
    }

    pub(crate) fn flate_wrap(
        kind: FlateKind,
        inner: PlanKind,
        uncompressed_size: i64,
    ) -> Result<Self, Box<EvalAltResult>> {
        let compressed_len = inner.logical_size();
        let size = check_non_neg_u64(uncompressed_size, "uncompressed size")?;
        Ok(Self::Flate {
            kind,
            compressed: Box::new(inner),
            compressed_len,
            uncompressed_size: size,
        })
    }

    pub(crate) fn from_extents_array(
        items: Array,
        fn_name: &str,
    ) -> Result<Self, Box<EvalAltResult>> {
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
        Ok(Self::Extents { parts, total_len })
    }

    pub(crate) fn logical_size(&self) -> u64 {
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

    pub(crate) fn approx_bytes(&self) -> usize {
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

    pub(crate) fn validate_bounds(
        &self,
        archive_size: u64,
        sibling_sizes: &[u64],
    ) -> Result<(), String> {
        match self {
            Self::Slice {
                source,
                offset,
                len,
            } => {
                let bound = match source {
                    None => archive_size,
                    Some(idx) => *sibling_sizes
                        .get(*idx)
                        .ok_or_else(|| format!("invalid sibling source index {idx}"))?,
                };
                let end = offset
                    .checked_add(*len)
                    .ok_or_else(|| "slice offset + len overflow".to_string())?;
                if end > bound {
                    return Err(format!(
                        "slice [{offset}..{end}) exceeds source size {bound}"
                    ));
                }
                Ok(())
            }
            Self::Memory(_) | Self::Sparse { .. } => Ok(()),
            Self::Flate { compressed, .. } => {
                compressed.validate_bounds(archive_size, sibling_sizes)
            }
            Self::Xor { inner, key } => {
                if key.is_empty() {
                    return Err("XOR key must not be empty".to_string());
                }
                inner.validate_bounds(archive_size, sibling_sizes)
            }
            Self::Extents { parts, .. } => {
                for p in parts {
                    p.validate_bounds(archive_size, sibling_sizes)?;
                }
                Ok(())
            }
        }
    }

    pub(crate) fn collect_sibling_indices(&self, out: &mut BTreeSet<usize>) {
        match self {
            Self::Slice {
                source: Some(idx), ..
            } => {
                out.insert(*idx);
            }
            Self::Slice { source: None, .. } | Self::Memory(_) | Self::Sparse { .. } => {}
            Self::Flate { compressed, .. } => compressed.collect_sibling_indices(out),
            Self::Xor { inner, .. } => inner.collect_sibling_indices(out),
            Self::Extents { parts, .. } => {
                for p in parts {
                    p.collect_sibling_indices(out);
                }
            }
        }
    }

    pub(crate) fn materialize(&self, mctx: &mut MaterializeCtx<'_>) -> VfsResult<BlobPlan> {
        match self {
            Self::Slice {
                source,
                offset,
                len,
            } => {
                let base = match source {
                    None => mctx.archive_plan,
                    Some(idx) => mctx.sibling_plans.get(idx).ok_or_else(|| {
                        VfsError::not_found(format!("missing sibling blob index {idx}"))
                    })?,
                };
                base.subrange(LogicalRange::exact(*offset, *len))
            }
            Self::Memory(bytes) => Ok(BlobPlan::from_memory(bytes.clone())),
            Self::Sparse { len } => Ok(BlobPlan::from_extents(ExtentTable::try_new(vec![
                ExtentSegment {
                    len: *len,
                    source: None,
                },
            ])?)),
            Self::Flate {
                kind,
                compressed,
                compressed_len,
                uncompressed_size,
            } => {
                let seq = mctx.flate_seq;
                mctx.flate_seq = mctx.flate_seq.wrapping_add(1);
                let upstream_plan = compressed.materialize(mctx)?;
                let stream_id = NodeKey::ROOT_SEED
                    .derive_bytes(b"script")
                    .derive(mctx.script_hash)
                    .derive(mctx.sibling_deps_tag)
                    .derive(mctx.entry_id as u64)
                    .derive(seq)
                    .as_u64();
                Ok(BlobPlan::from_reader(
                    Arc::new(
                        FlateStreamReader::new(
                            upstream_plan,
                            *compressed_len,
                            *kind,
                            *uncompressed_size,
                        )
                        .with_pooled_seek_index(
                            mctx.decode_pool,
                            SeekIndexKey {
                                fingerprint: mctx.fingerprint,
                                stream_id,
                            },
                        ),
                    ),
                    LogicalRange::exact(0, *uncompressed_size),
                ))
            }
            Self::Xor { inner, key } => {
                let base = inner.materialize(mctx)?;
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
                            let sub = other.materialize(mctx)?;
                            segments.push(ExtentSegment {
                                len,
                                source: Some(sub),
                            });
                        }
                    }
                }
                Ok(BlobPlan::from_extents(ExtentTable::try_new(segments)?))
            }
        }
    }
}

fn compute_sibling_deps_tag(deps: &[SiblingDep]) -> u64 {
    if deps.is_empty() {
        return 0;
    }
    let mut k = NodeKey::ROOT_SEED.derive_bytes(b"sibling_deps");
    for dep in deps {
        k = k.derive_bytes(dep.name.as_bytes());
        match dep.fingerprint {
            Some(fp) => {
                k = k
                    .derive(1)
                    .derive(fp.key.as_u64())
                    .derive(fp.size.unwrap_or(u64::MAX))
                    .derive(fp.transform_hash);
                if let Some(ts) = fp.modified {
                    k = k.derive_pair(ts.secs() as u64, u64::from(ts.nanos()));
                } else {
                    k = k.derive(0);
                }
            }
            None => {
                k = k.derive(0);
            }
        }
    }
    // Ensure a non-empty dep set never collides with the "no sibling deps" sentinel 0.
    let raw = k.as_u64();
    if raw == 0 { 1 } else { raw }
}

#[derive(Debug)]
pub(crate) struct ScriptToc {
    tree: ArchiveTree,
    plans: Vec<PlanKind>,
    /// Sibling filenames referenced by `PlanKind::Slice { source: Some(idx), .. }`.
    /// Stored as names (never `BlobPlan`s) so `ArchivePool` retains zero OS handles and stays
    /// sink-agnostic across `SyncThreadPool` and `AsyncEventLoop` sinks sharing one pool.
    sibling_names: Vec<Arc<str>>,
    sibling_deps: Vec<SiblingDep>,
    sibling_deps_tag: u64,
    approx_bytes: usize,
    fingerprint: BlobFingerprint,
    script_hash: u64,
    decode_pool: Arc<DecodedEntryCache>,
}

impl ArchiveToc for ScriptToc {
    fn tree(&self) -> &ArchiveTree {
        &self.tree
    }

    fn approx_bytes(&self) -> usize {
        self.approx_bytes
    }

    fn sibling_deps(&self) -> &[SiblingDep] {
        &self.sibling_deps
    }

    fn sibling_deps_tag(&self) -> u64 {
        self.sibling_deps_tag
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
        _archive_size: u64,
        siblings: Option<Arc<dyn SiblingResolver>>,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<BlobPlan>> {
        let Some(plan_kind) = self.plans.get(entry.entry_id) else {
            return MaybeAsync::ready(Err(VfsError::not_found(format!(
                "script archive entry missing: {}",
                entry.path
            ))));
        };

        let mut needed = BTreeSet::new();
        plan_kind.collect_sibling_indices(&mut needed);

        // Fast synchronous path when the entry only slices the primary archive / memory / sparse.
        if needed.is_empty() {
            let empty = HashMap::new();
            let mut mctx = MaterializeCtx {
                archive_plan: &archive_plan,
                sibling_plans: &empty,
                decode_pool: &self.decode_pool,
                fingerprint: self.fingerprint,
                script_hash: self.script_hash,
                sibling_deps_tag: self.sibling_deps_tag,
                entry_id: entry.entry_id,
                flate_seq: 0,
            };
            return MaybeAsync::ready(plan_kind.materialize(&mut mctx));
        }

        let Some(resolver) = siblings else {
            return MaybeAsync::ready(Err(VfsError::not_found(
                "companion sibling resolver unavailable for cross-file archive entry",
            )));
        };

        // Resolve only the companion sibling(s) referenced by this entry using the caller's
        // sink-specialized resolver (synchronous ready fast path on Dokany/SyncLocal, async on IOCP/WebDAV).
        let entry_id = entry.entry_id;
        let ctx = ctx.clone();
        let mut resolved_sync: HashMap<usize, BlobPlan> = HashMap::with_capacity(needed.len());
        let mut pending_iter = needed.into_iter();
        while let Some(idx) = pending_iter.next() {
            let Some(name) = self.sibling_names.get(idx) else {
                return MaybeAsync::ready(Err(VfsError::not_found(format!(
                    "missing sibling name for source index {idx}"
                ))));
            };
            match resolver.open_sibling(name, &ctx).try_into_ready() {
                Ok(Ok(Some(sb))) => {
                    resolved_sync.insert(idx, sb.plan);
                }
                Ok(Ok(None)) => {
                    return MaybeAsync::ready(Err(VfsError::not_found(format!(
                        "companion sibling file disappeared: '{name}'"
                    ))));
                }
                Ok(Err(e)) => return MaybeAsync::ready(Err(e)),
                Err(first_fut) => {
                    let rest: Vec<usize> = pending_iter.collect();
                    let this = self;
                    return MaybeAsync::pending(async move {
                        let first_name = &this.sibling_names[idx];
                        let first_sb = first_fut.await?.ok_or_else(|| {
                            VfsError::not_found(format!(
                                "companion sibling file disappeared: '{first_name}'"
                            ))
                        })?;
                        resolved_sync.insert(idx, first_sb.plan);
                        for next_idx in rest {
                            let next_name = this.sibling_names.get(next_idx).ok_or_else(|| {
                                VfsError::not_found(format!(
                                    "missing sibling name for source index {next_idx}"
                                ))
                            })?;
                            let sb = resolver
                                .open_sibling(next_name, &ctx)
                                .await?
                                .ok_or_else(|| {
                                    VfsError::not_found(format!(
                                        "companion sibling file disappeared: '{next_name}'"
                                    ))
                                })?;
                            resolved_sync.insert(next_idx, sb.plan);
                        }
                        let mut mctx = MaterializeCtx {
                            archive_plan: &archive_plan,
                            sibling_plans: &resolved_sync,
                            decode_pool: &this.decode_pool,
                            fingerprint: this.fingerprint,
                            script_hash: this.script_hash,
                            sibling_deps_tag: this.sibling_deps_tag,
                            entry_id,
                            flate_seq: 0,
                        };
                        this.plans[entry_id].materialize(&mut mctx)
                    });
                }
            }
        }

        let mut mctx = MaterializeCtx {
            archive_plan: &archive_plan,
            sibling_plans: &resolved_sync,
            decode_pool: &self.decode_pool,
            fingerprint: self.fingerprint,
            script_hash: self.script_hash,
            sibling_deps_tag: self.sibling_deps_tag,
            entry_id,
            flate_seq: 0,
        };
        MaybeAsync::ready(plan_kind.materialize(&mut mctx))
    }
}

pub(crate) struct TocCollector {
    archive_size: u64,
    fallback_ts: Timestamps,
    builder: ArchiveTreeBuilder,
    plans: Vec<PlanKind>,
    /// Temporary `BlobPlan`s kept ONLY during cold-path TOC parsing so repeated `open_sibling`
    /// calls within one script execution reuse the same open handle; dropped on `finish()`.
    cold_sibling_plans: Vec<BlobPlan>,
    sibling_names: Vec<Arc<str>>,
    sibling_sizes: Vec<u64>,
    sibling_by_name: HashMap<String, Option<usize>>,
    sibling_deps: Vec<SiblingDep>,
    attrs_intern: HashMap<Vec<(String, String)>, NodeAttrs>,
}

impl TocCollector {
    pub(crate) fn new(
        archive_size: u64,
        duplicate_policy: DuplicateEntryPolicy,
        fallback_ts: Timestamps,
    ) -> Self {
        Self {
            archive_size,
            fallback_ts,
            builder: ArchiveTreeBuilder::new(duplicate_policy),
            plans: Vec::new(),
            cold_sibling_plans: Vec::new(),
            sibling_names: Vec::new(),
            sibling_sizes: Vec::new(),
            sibling_by_name: HashMap::new(),
            sibling_deps: Vec::new(),
            attrs_intern: HashMap::new(),
        }
    }

    pub(crate) fn intern_attrs(&mut self, map: &Map) -> Option<NodeAttrs> {
        if map.is_empty() {
            return None;
        }
        let mut pairs: Vec<(String, String)> = Vec::with_capacity(map.len());
        for (k, v) in map {
            if k.is_empty() || v.is_unit() {
                continue;
            }
            pairs.push((k.to_string(), v.to_string()));
        }
        if pairs.is_empty() {
            return None;
        }
        pairs.sort();
        if let Some(existing) = self.attrs_intern.get(&pairs) {
            return Some(Arc::clone(existing));
        }
        let attrs = node_attrs_from_pairs(
            pairs
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str())),
        )?;
        self.attrs_intern.insert(pairs, Arc::clone(&attrs));
        Some(attrs)
    }

    /// Returns a cached sibling `(plan, size, index)` if `query_name` was already probed during
    /// this script invocation: `Some(Some(..))` = hit present, `Some(None)` = hit absent,
    /// `None` = not yet queried.
    pub(crate) fn lookup_cached_sibling(
        &self,
        query_name: &str,
    ) -> Option<Option<(BlobPlan, u64, usize)>> {
        self.sibling_by_name.get(query_name).map(|opt| {
            opt.map(|idx| {
                (
                    self.cold_sibling_plans[idx].clone(),
                    self.sibling_sizes[idx],
                    idx,
                )
            })
        })
    }

    pub(crate) fn record_sibling(
        &mut self,
        query_name: &str,
        blob: Option<SiblingBlob>,
    ) -> Result<Option<(BlobPlan, u64, usize)>, Box<EvalAltResult>> {
        if let Some(cached) = self.lookup_cached_sibling(query_name) {
            return Ok(cached);
        }
        if self.sibling_deps.len() >= MAX_OPEN_SIBLINGS {
            return Err(err_rt(format!(
                "script exceeded maximum companion sibling lookups ({MAX_OPEN_SIBLINGS})"
            )));
        }
        match blob {
            None => {
                self.sibling_by_name.insert(query_name.to_string(), None);
                self.sibling_deps.push(SiblingDep {
                    name: Arc::from(query_name),
                    fingerprint: None,
                });
                Ok(None)
            }
            Some(sb) => {
                let idx = self.cold_sibling_plans.len();
                let plan_clone = sb.plan.clone();
                let size = sb.size;
                let name_arc: Arc<str> = Arc::from(query_name);
                self.cold_sibling_plans.push(sb.plan);
                self.sibling_names.push(Arc::clone(&name_arc));
                self.sibling_sizes.push(size);
                self.sibling_by_name
                    .insert(query_name.to_string(), Some(idx));
                self.sibling_deps.push(SiblingDep {
                    name: name_arc,
                    fingerprint: Some(sb.fingerprint),
                });
                Ok(Some((plan_clone, size, idx)))
            }
        }
    }

    pub(crate) fn emit_dir(&mut self, raw_path: &str) -> Result<(), Box<EvalAltResult>> {
        self.builder
            .insert_dir(raw_path)
            .map_err(|e| err_rt(e.to_string()))
    }

    pub(crate) fn emit_file(
        &mut self,
        raw_path: &str,
        plan: PlanKind,
        attrs: Option<NodeAttrs>,
    ) -> Result<(), Box<EvalAltResult>> {
        if self.builder.entry_count() >= MAX_EMITTED_ENTRIES {
            return Err(err_rt(format!(
                "script emitted more than {MAX_EMITTED_ENTRIES} entries"
            )));
        }
        plan.validate_bounds(self.archive_size, &self.sibling_sizes)
            .map_err(err_rt)?;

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
            .insert_file_with_attrs(raw_path, rec_idx, size, self.fallback_ts, attrs)
            .map_err(|e| err_rt(e.to_string()))?
            .is_some()
        {
            self.plans.push(plan);
        }
        Ok(())
    }

    pub(crate) fn finish(
        self,
        fingerprint: BlobFingerprint,
        script_hash: u64,
        decode_pool: Arc<DecodedEntryCache>,
    ) -> ScriptToc {
        let tree = self.builder.finish();
        let plan_bytes: usize = self.plans.iter().map(PlanKind::approx_bytes).sum();
        let sib_bytes = self.sibling_names.iter().map(|n| 24 + n.len()).sum::<usize>()
            + self.sibling_deps.len() * 64;
        let approx_bytes = tree.approx_bytes() + plan_bytes + sib_bytes;
        let sibling_deps_tag = compute_sibling_deps_tag(&self.sibling_deps);
        ScriptToc {
            tree,
            plans: self.plans,
            sibling_names: self.sibling_names,
            sibling_deps: self.sibling_deps,
            sibling_deps_tag,
            approx_bytes,
            fingerprint,
            script_hash,
            decode_pool,
        }
    }
}
