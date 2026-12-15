use std::fmt;
use std::sync::Arc;

use anymount_core::{
    BlobPlan, Capabilities, FsNode, InPlaceKernel, IoCtx, MaybeAsync, Mutability, NodeKey,
    NodeKind, NodeMeta, VfsPathRef, VfsResult, VolumeSpace, XorRepeatingKeyKernel,
};

/// Repeating-key XOR operator supporting both single-Blob roots and Tree broadcasting.
/// Preserves zero-copy Stage 1 algebraic kernel folding on `BlobPlan` and domain-isolates `NodeKey`.
#[derive(Clone)]
pub struct XorNode {
    upstream: Arc<dyn FsNode>,
    kernel: Arc<XorRepeatingKeyKernel>,
    scope_tag: u64,
    transform_tag: u64,
    suffix_filter: Option<Arc<str>>,
    match_case: bool,
}

impl fmt::Debug for XorNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XorNode")
            .field("key_len", &self.kernel.key().len())
            .field("scope_tag", &self.scope_tag)
            .field("suffix_filter", &self.suffix_filter)
            .finish()
    }
}

impl XorNode {
    pub fn try_new(
        upstream: Arc<dyn FsNode>,
        key: Arc<[u8]>,
        scope_tag: u64,
        suffix_filter: Option<Arc<str>>,
        match_case: bool,
    ) -> VfsResult<Self> {
        let transform_tag = NodeKey::ROOT_SEED
            .derive(scope_tag)
            .derive_bytes(&key)
            .as_u64();
        let kernel = Arc::new(XorRepeatingKeyKernel::try_new(key)?);
        Ok(Self {
            upstream,
            kernel,
            scope_tag,
            transform_tag,
            suffix_filter,
            match_case,
        })
    }

    fn matches_name(&self, name: &str) -> bool {
        let Some(suffix) = &self.suffix_filter else {
            return true;
        };
        if self.match_case {
            name.ends_with(suffix.as_ref())
        } else {
            let nb = name.as_bytes();
            let sb = suffix.as_bytes();
            nb.len() >= sb.len() && nb[nb.len() - sb.len()..].eq_ignore_ascii_case(sb)
        }
    }

    fn transform_meta(&self, mut meta: NodeMeta, applied: bool) -> NodeMeta {
        meta.key = meta.key.derive(self.scope_tag);
        if applied && let NodeKind::Blob(blob) = meta.kind {
            meta.kind = NodeKind::Blob(blob.with_transform_tag(self.transform_tag));
        }
        meta
    }
}

impl FsNode for XorNode {
    fn capabilities(&self) -> Capabilities {
        let mut caps = self.upstream.capabilities();
        caps.mutability = Mutability::ReadOnly;
        caps
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        let this = self.clone();
        let name_matches = path
            .file_name()
            .map(|n| self.matches_name(n))
            .unwrap_or(self.suffix_filter.is_none());
        self.upstream.lookup(ctx, path).map(move |res| {
            res.map(|meta| {
                let applied = meta.is_blob() && name_matches;
                this.transform_meta(meta, applied)
            })
        })
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        let this = self.clone();
        self.upstream.list(ctx, path, limit).map(move |res| {
            res.map(|v| {
                v.into_iter()
                    .map(|m| {
                        let applied = m.is_blob() && this.matches_name(&m.canonical_name);
                        this.transform_meta(m, applied)
                    })
                    .collect()
            })
        })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        let this = self.clone();
        let name_matches = path
            .file_name()
            .map(|n| self.matches_name(n))
            .unwrap_or(self.suffix_filter.is_none());
        self.upstream.open_read(ctx, path).map(move |res| {
            res.map(|(meta, plan)| {
                let applied = meta.is_blob() && name_matches;
                let meta = this.transform_meta(meta, applied);
                if !applied {
                    return (meta, plan);
                }
                let k: Arc<dyn InPlaceKernel> =
                    Arc::clone(&this.kernel) as Arc<dyn InPlaceKernel>;
                let transformed = plan.with_kernel(k);
                (meta, transformed)
            })
        })
    }

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        self.upstream
            .volume_space_hint(ctx)
            .map(|opt| opt.map(VolumeSpace::as_read_only))
    }
}
