use std::fmt;
use std::sync::Arc;

use anymount_core::{
    BlobPlan, Capabilities, FsNode, IoCtx, LogicalRange, MaybeAsync, Mutability, NodeKey, NodeKind,
    NodeMeta, RangeLen, VfsPathRef, VfsResult, VolumeSpace,
};

/// Zero-copy fixed-offset slicing operator (`LogicalRange` composition + automatic `offset_bias` shift).
#[derive(Clone)]
pub struct SubRangeNode {
    upstream: Arc<dyn FsNode>,
    slice: LogicalRange,
    scope_tag: u64,
    transform_tag: u64,
}

impl fmt::Debug for SubRangeNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubRangeNode")
            .field("slice", &self.slice)
            .field("scope_tag", &self.scope_tag)
            .finish()
    }
}

impl SubRangeNode {
    pub fn new(upstream: Arc<dyn FsNode>, slice: LogicalRange, scope_tag: u64) -> Self {
        let len_tag = match slice.len {
            RangeLen::Exact(n) => n,
            RangeLen::LiveToEof => u64::MAX,
        };
        let transform_tag = NodeKey::ROOT_SEED
            .derive(scope_tag)
            .derive(slice.base_offset)
            .derive(len_tag)
            .as_u64();
        Self {
            upstream,
            slice,
            scope_tag,
            transform_tag,
        }
    }

    fn adjusted_size(&self, orig: Option<u64>) -> Option<u64> {
        let orig = orig?;
        let avail = orig.saturating_sub(self.slice.base_offset);
        Some(match self.slice.len {
            RangeLen::LiveToEof => avail,
            RangeLen::Exact(n) => avail.min(n),
        })
    }

    fn transform_meta(&self, mut meta: NodeMeta) -> NodeMeta {
        meta.key = meta.key.derive(self.scope_tag);
        if let NodeKind::Blob(mut blob) = meta.kind {
            blob.size = self.adjusted_size(blob.size);
            meta.kind = NodeKind::Blob(blob.with_transform_tag(self.transform_tag));
        }
        meta
    }
}

impl FsNode for SubRangeNode {
    fn capabilities(&self) -> Capabilities {
        let mut caps = self.upstream.capabilities();
        caps.mutability = Mutability::ReadOnly;
        caps
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        let this = self.clone();
        self.upstream
            .lookup(ctx, path)
            .map(move |res| res.map(|m| this.transform_meta(m)))
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        let this = self.clone();
        self.upstream.list(ctx, path, limit).map(move |res| {
            res.map(|v| v.into_iter().map(|m| this.transform_meta(m)).collect())
        })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        let this = self.clone();
        self.upstream.open_read(ctx, path).map(move |res| {
            res.and_then(|(meta, plan)| {
                let meta = this.transform_meta(meta);
                let sliced = plan.subrange(this.slice)?;
                Ok((meta, sliced))
            })
        })
    }

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        self.upstream
            .volume_space_hint(ctx)
            .map(|opt| opt.map(VolumeSpace::as_read_only))
    }
}
