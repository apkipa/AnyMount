//! Composable native `BlobPlan` recipes emitted by Rhai scripts, plus `ScriptToc` & `TocCollector`.

use std::sync::Arc;

use anymount_archive::{
    ArchiveEntryMeta, ArchiveToc, ArchiveTree, ArchiveTreeBuilder, DecodedEntryCache,
    DuplicateEntryPolicy, FlateKind, FlateStreamReader, SeekIndexKey,
};
use anymount_core::{
    BlobFingerprint, BlobPlan, Bytes, ExtentSegment, ExtentTable, IoCtx, LogicalRange, MaybeAsync,
    NodeKey, Timestamps, VfsError, VfsPath, VfsResult, XorRepeatingKeyKernel,
};
use rhai::{Array, EvalAltResult};

use crate::rhai_api::{check_non_neg_u64, err_rt};

const MAX_EMITTED_ENTRIES: usize = 500_000;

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
    pub(crate) decode_pool: &'a Arc<DecodedEntryCache>,
    pub(crate) fingerprint: BlobFingerprint,
    pub(crate) script_hash: u64,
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
            compressed: Box::new(Self::Slice { offset: off, len: z }),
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

    pub(crate) fn validate_bounds(&self, archive_size: u64) -> Result<(), String> {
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
            Self::Flate { compressed, .. } => compressed.validate_bounds(archive_size),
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

    pub(crate) fn materialize(&self, mctx: &mut MaterializeCtx<'_>) -> VfsResult<BlobPlan> {
        match self {
            Self::Slice { offset, len } => {
                mctx.archive_plan.subrange(LogicalRange::exact(*offset, *len))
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

#[derive(Debug)]
pub(crate) struct ScriptToc {
    tree: ArchiveTree,
    plans: Vec<PlanKind>,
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
        let mut mctx = MaterializeCtx {
            archive_plan: &archive_plan,
            decode_pool: &self.decode_pool,
            fingerprint: self.fingerprint,
            script_hash: self.script_hash,
            entry_id: entry.entry_id,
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
    ) -> Result<(), Box<EvalAltResult>> {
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

    pub(crate) fn finish(
        self,
        fingerprint: BlobFingerprint,
        script_hash: u64,
        decode_pool: Arc<DecodedEntryCache>,
    ) -> ScriptToc {
        let tree = self.builder.finish();
        let plan_bytes: usize = self.plans.iter().map(PlanKind::approx_bytes).sum();
        let approx_bytes = tree.approx_bytes() + plan_bytes;
        ScriptToc {
            tree,
            plans: self.plans,
            approx_bytes,
            fingerprint,
            script_hash,
            decode_pool,
        }
    }
}
