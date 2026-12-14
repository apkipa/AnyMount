use crate::async_util::{IoCtx, MaybeAsync};
use crate::blob::{BlobPlan, ReadIntoOut};
use crate::error::{VfsError, VfsResult};
use crate::meta::{Capabilities, NodeMeta, Timestamp, VolumeSpace};
use crate::path::VfsPathRef;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateDisposition {
    OpenExisting,
    CreateNew,
    OpenOrCreate,
    TruncateExisting,
    CreateOrTruncate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOffset {
    At(u64),
    Append,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteKind {
    Any,
    FileOnly,
    DirOnly,
}

/// Partial attribute patch applied to a file or directory (`None` keeps the existing value).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BasicAttrPatch {
    pub created: Option<Timestamp>,
    pub modified: Option<Timestamp>,
    pub accessed: Option<Timestamp>,
    pub readonly_attr: Option<bool>,
}

/// Unified VFS graph wire port (`FsNode`).
///
/// Read operations are required; mutation operations default to `Err(VfsError::read_only(...))`
/// and are overridden by writable sources/operators (matching OpenDAL / DataFusion / `dav-server`).
/// Callers needing upfront read-only detection inspect `self.capabilities().mutability`.
pub trait FsNode: Send + Sync {
    fn capabilities(&self) -> Capabilities;
    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>>;
    /// Lists directory entries. `limit` is an optional early-stop cap (e.g. `Some(1)` for emptiness
    /// checks) that must NEVER be pushed past `filter`/`overlay`/`combine` shadowing layers.
    /// Exact single-name queries use `lookup()`; Windows `* ? < > "` wildcards are evaluated at the Sink.
    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>>;
    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>>;

    fn volume_space_hint(&self, _ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        MaybeAsync::ready(None)
    }

    fn open_mutable(
        &self,
        _ctx: &IoCtx,
        _path: VfsPathRef<'_>,
        _disposition: CreateDisposition,
        _read_access: bool,
    ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)>> {
        MaybeAsync::ready(Err(VfsError::read_only("node is read-only")))
    }

    fn create_dir(&self, _ctx: &IoCtx, _path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        MaybeAsync::ready(Err(VfsError::read_only("node is read-only")))
    }

    fn check_deletable(
        &self,
        _ctx: &IoCtx,
        _path: VfsPathRef<'_>,
        _kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        MaybeAsync::ready(Err(VfsError::read_only("node is read-only")))
    }

    fn delete(
        &self,
        _ctx: &IoCtx,
        _path: VfsPathRef<'_>,
        _kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        MaybeAsync::ready(Err(VfsError::read_only("node is read-only")))
    }

    fn rename(
        &self,
        _ctx: &IoCtx,
        _from: VfsPathRef<'_>,
        _to: VfsPathRef<'_>,
        _replace_if_exists: bool,
    ) -> MaybeAsync<VfsResult<()>> {
        MaybeAsync::ready(Err(VfsError::read_only("node is read-only")))
    }

    fn set_basic_attrs(
        &self,
        _ctx: &IoCtx,
        _path: VfsPathRef<'_>,
        _patch: BasicAttrPatch,
    ) -> MaybeAsync<VfsResult<()>> {
        MaybeAsync::ready(Err(VfsError::read_only("node is read-only")))
    }
}

/// Handle-scoped mutable blob operations bound directly to the opened handle
/// (safe across POSIX unlink-while-open and rename-while-open).
///
/// Sync handles override `read_into` / `write_slice` for zero-copy borrowed I/O;
/// Async handles implement `read_owned` / `write_owned` directly with owned `Vec<u8>`.
pub trait MutableBlobHandle: Send + Sync {
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        match self.read_owned(ctx, offset, dst.len()).try_into_ready() {
            Ok(Ok(bytes)) => {
                let n = bytes.len().min(dst.len());
                dst[..n].copy_from_slice(&bytes[..n]);
                Ok(ReadIntoOut::Filled(n))
            }
            Ok(Err(e)) => Err(e),
            Err(fut) => Ok(ReadIntoOut::Pending(fut)),
        }
    }

    fn read_owned(
        &self,
        ctx: &IoCtx,
        offset: u64,
        len: usize,
    ) -> MaybeAsync<VfsResult<Vec<u8>>>;

    fn write_slice(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: &[u8],
    ) -> MaybeAsync<VfsResult<usize>> {
        self.write_owned(ctx, offset, data.to_vec())
    }

    fn write_owned(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: Vec<u8>,
    ) -> MaybeAsync<VfsResult<usize>>;

    fn set_len(&self, ctx: &IoCtx, new_len: u64) -> MaybeAsync<VfsResult<()>>;
    fn flush(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<()>>;
    fn current_meta(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<NodeMeta>>;
    fn set_basic_attrs(&self, ctx: &IoCtx, patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>>;
}
