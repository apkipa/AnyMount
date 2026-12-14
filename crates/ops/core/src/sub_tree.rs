use std::fmt;
use std::sync::Arc;

use anymount_core::{
    BasicAttrPatch, BlobPlan, Capabilities, CreateDisposition, DeleteKind, FsNode, IoCtx,
    MaybeAsync, MutableBlobHandle, NodeMeta, VfsError, VfsErrorKind, VfsPath, VfsPathRef,
    VfsResult, VolumeSpace,
};

/// Projects a sub-path (directory or single Blob) of an upstream `FsNode` as the new root.
#[derive(Clone)]
pub struct SubTreeNode {
    upstream: Arc<dyn FsNode>,
    prefix: VfsPath,
    scope_tag: u64,
}

impl fmt::Debug for SubTreeNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubTreeNode")
            .field("prefix", &self.prefix)
            .finish()
    }
}

impl SubTreeNode {
    pub fn new(upstream: Arc<dyn FsNode>, prefix: VfsPath, scope_tag: u64) -> Self {
        Self {
            upstream,
            prefix,
            scope_tag,
        }
    }

    fn map_path(&self, rel: VfsPathRef<'_>) -> VfsPath {
        self.prefix.as_ref().join(rel)
    }
}

impl FsNode for SubTreeNode {
    fn capabilities(&self) -> Capabilities {
        self.upstream.capabilities()
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        let full = self.map_path(path);
        let tag = self.scope_tag;
        let is_root = path.is_root();
        self.upstream.lookup(ctx, full.as_ref()).map(move |res| {
            res.map(|mut m| {
                m.key = m.key.derive(tag);
                if is_root {
                    m.canonical_name = Arc::from("");
                }
                m
            })
        })
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        let full = self.map_path(path);
        let tag = self.scope_tag;
        self.upstream.list(ctx, full.as_ref(), limit).map(move |res| {
            res.map(|mut v| {
                for m in &mut v {
                    m.key = m.key.derive(tag);
                }
                v
            })
        })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        let full = self.map_path(path);
        let tag = self.scope_tag;
        self.upstream.open_read(ctx, full.as_ref()).map(move |res| {
            res.map(|(mut m, out)| {
                m.key = m.key.derive(tag);
                (m, out)
            })
        })
    }

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        self.upstream.volume_space_hint(ctx)
    }

    fn open_mutable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        disposition: CreateDisposition,
        read_access: bool,
    ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)>> {
        let full = self.map_path(path);
        let tag = self.scope_tag;
        self.upstream
            .open_mutable(ctx, full.as_ref(), disposition, read_access)
            .map(move |res| {
                res.map(|(mut m, h)| {
                    m.key = m.key.derive(tag);
                    (m, h)
                })
            })
    }

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        let full = self.map_path(path);
        let tag = self.scope_tag;
        self.upstream.create_dir(ctx, full.as_ref()).map(move |res| {
            res.map(|mut m| {
                m.key = m.key.derive(tag);
                m
            })
        })
    }

    fn check_deletable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        if path.is_root() {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::Busy,
                "cannot delete sub_tree root",
            )));
        }
        let full = self.map_path(path);
        self.upstream.check_deletable(ctx, full.as_ref(), kind)
    }

    fn delete(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        if path.is_root() {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::Busy,
                "cannot delete sub_tree root",
            )));
        }
        let full = self.map_path(path);
        self.upstream.delete(ctx, full.as_ref(), kind)
    }

    fn rename(
        &self,
        ctx: &IoCtx,
        from: VfsPathRef<'_>,
        to: VfsPathRef<'_>,
        replace_if_exists: bool,
    ) -> MaybeAsync<VfsResult<()>> {
        if from.is_root() || to.is_root() {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::Busy,
                "cannot rename sub_tree root",
            )));
        }
        let src = self.map_path(from);
        let dst = self.map_path(to);
        self.upstream
            .rename(ctx, src.as_ref(), dst.as_ref(), replace_if_exists)
    }

    fn set_basic_attrs(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        patch: BasicAttrPatch,
    ) -> MaybeAsync<VfsResult<()>> {
        let full = self.map_path(path);
        self.upstream.set_basic_attrs(ctx, full.as_ref(), patch)
    }
}
