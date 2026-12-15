use std::fmt;
use std::sync::Arc;

use anymount_core::{
    BlobPlan, Capabilities, FsNode, IoCtx, MaybeAsync, Mutability, NodeMeta, VfsPathRef, VfsResult,
    VolumeSpace,
};

/// Explicitly strips write capability from an upstream `FsNode`.
#[derive(Clone)]
pub struct ReadOnlyNode {
    upstream: Arc<dyn FsNode>,
}

impl fmt::Debug for ReadOnlyNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadOnlyNode").finish()
    }
}

impl ReadOnlyNode {
    pub fn new(upstream: Arc<dyn FsNode>) -> Self {
        Self { upstream }
    }
}

impl FsNode for ReadOnlyNode {
    fn capabilities(&self) -> Capabilities {
        let mut caps = self.upstream.capabilities();
        caps.mutability = Mutability::ReadOnly;
        caps
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        self.upstream.lookup(ctx, path)
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        self.upstream.list(ctx, path, limit)
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        self.upstream.open_read(ctx, path)
    }

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        self.upstream
            .volume_space_hint(ctx)
            .map(|opt| opt.map(VolumeSpace::as_read_only))
    }
}
