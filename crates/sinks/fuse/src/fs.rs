//! Async `fuse3::raw::Filesystem` implementation, `ReaddirPlusStream`, and POSIX metadata mapping.

use std::ffi::{OsStr, OsString};
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use anymount_core::{
    BasicAttrPatch, BlobExecutor, BlobPlan, CancelToken, CreateDisposition, DeleteKind, FsNode,
    IoCtx, MutableBlobHandle, NodeKey, NodeKind, NodeMeta, Timestamp, VfsError, VfsErrorKind,
    VfsPath, WriteOffset,
};
use bytes::Bytes;
use fuse3::raw::prelude::*;
use fuse3::{Errno, Inode};
use futures_lite::stream::{self, Stream};
use parking_lot::Mutex;
use sharded_slab::Slab;

use crate::inode::{InodeAttrTarget, InodeTable};

const DEFAULT_BLKSIZE: u32 = 4096;
const DEFAULT_MAX_WRITE: u32 = 1024 * 1024;
const DEFAULT_FALLBACK_TOTAL_BYTES: u64 = 32 * 1024 * 1024 * 1024;
const DEFAULT_FALLBACK_FREE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const RENAME_NOREPLACE: u32 = 1 << 0;
const RENAME_EXCHANGE: u32 = 1 << 1;

fn map_vfs_err(e: VfsError) -> Errno {
    let code = match e.kind() {
        VfsErrorKind::NotFound | VfsErrorKind::ParentNotFound => libc::ENOENT,
        VfsErrorKind::AlreadyExists => libc::EEXIST,
        VfsErrorKind::NotADirectory => libc::ENOTDIR,
        VfsErrorKind::IsADirectory => libc::EISDIR,
        VfsErrorKind::DirectoryNotEmpty => libc::ENOTEMPTY,
        VfsErrorKind::Busy | VfsErrorKind::DeletePending => libc::EBUSY,
        VfsErrorKind::ReadOnly => libc::EROFS,
        VfsErrorKind::PermissionDenied => libc::EACCES,
        VfsErrorKind::CrossDevice => libc::EXDEV,
        VfsErrorKind::InvalidPath => libc::EINVAL,
        VfsErrorKind::NameTooLong => libc::ENAMETOOLONG,
        VfsErrorKind::OutOfSpace => libc::ENOSPC,
        VfsErrorKind::Unsupported => libc::EOPNOTSUPP,
        VfsErrorKind::Cancelled => libc::EINTR,
        VfsErrorKind::TimedOut => libc::ETIMEDOUT,
        VfsErrorKind::CorruptArchive
        | VfsErrorKind::BackendUnavailable
        | VfsErrorKind::Io => libc::EIO,
    };
    Errno::from(code)
}

fn join_segment_os(parent: &VfsPath, name: &OsStr) -> fuse3::Result<VfsPath> {
    let seg = name.to_str().ok_or_else(|| Errno::from(libc::EINVAL))?;
    parent
        .join_segment(seg)
        .map_err(|_| Errno::from(libc::EINVAL))
}

fn vfs_ts_to_fuse(ts: Option<Timestamp>) -> fuse3::Timestamp {
    match ts {
        Some(t) => fuse3::Timestamp::new(t.secs(), t.nanos()),
        None => fuse3::Timestamp::new(0, 0),
    }
}

fn fuse_ts_to_vfs(ts: fuse3::Timestamp) -> Timestamp {
    Timestamp::new(ts.sec, ts.nsec)
}

fn meta_to_attr_with(
    ino: Inode,
    meta: &NodeMeta,
    read_only: bool,
    uid: u32,
    gid: u32,
) -> FileAttr {
    let ro = read_only || meta.readonly_attr;
    let (kind, size, nlink, perm) = match &meta.kind {
        NodeKind::Tree => (FileType::Directory, 0u64, 2u32, if ro { 0o555 } else { 0o755 }),
        NodeKind::Blob(b) => (
            FileType::RegularFile,
            b.size.unwrap_or(0),
            1u32,
            if ro { 0o444 } else { 0o644 },
        ),
    };
    FileAttr {
        ino,
        size,
        blocks: size.div_ceil(512),
        atime: vfs_ts_to_fuse(meta.timestamps.accessed.or(meta.timestamps.modified)),
        mtime: vfs_ts_to_fuse(meta.timestamps.modified),
        ctime: vfs_ts_to_fuse(meta.timestamps.changed.or(meta.timestamps.modified)),
        kind,
        perm,
        nlink,
        uid,
        gid,
        rdev: 0,
        blksize: DEFAULT_BLKSIZE,
    }
}

struct DirSnapshot {
    dir_path: VfsPath,
    dir_ino: Inode,
    parent_ino: Inode,
    dir_meta: NodeMeta,
    parent_meta: NodeMeta,
    items: Vec<NodeMeta>,
}

struct DirHandle {
    open_meta: NodeMeta,
    snapshot: Mutex<Option<Arc<DirSnapshot>>>,
}

#[derive(Clone)]
enum OpenHandle {
    Dir(Arc<DirHandle>),
    ReadPlan {
        meta: NodeMeta,
        plan: BlobPlan,
    },
    Mutable {
        handle: Arc<dyn MutableBlobHandle>,
        append: bool,
    },
}

/// Lazy streaming `readdirplus` iterator with exact FUSE `nlookup` refcount accounting.
///
/// `"."` and `".."` never increment `nlookup`; child entries increment lazily when yielded, and
/// `Drop` rolls back the single boundary entry that overflowed the kernel reply buffer.
struct ReaddirPlusStream {
    inodes: Arc<InodeTable>,
    snap: Arc<DirSnapshot>,
    cursor: usize,
    ttl: Duration,
    uid: u32,
    gid: u32,
    read_only: bool,
    last_yielded_ino: Option<Inode>,
}

impl ReaddirPlusStream {
    fn new(
        inodes: Arc<InodeTable>,
        snap: Arc<DirSnapshot>,
        offset: u64,
        ttl: Duration,
        uid: u32,
        gid: u32,
        read_only: bool,
    ) -> Self {
        Self {
            inodes,
            snap,
            cursor: usize::try_from(offset).unwrap_or(usize::MAX),
            ttl,
            uid,
            gid,
            read_only,
            last_yielded_ino: None,
        }
    }

    fn entry_plus(&self, ino: Inode, meta: &NodeMeta, name: &str, offset: i64) -> DirectoryEntryPlus {
        let attr = meta_to_attr_with(ino, meta, self.read_only, self.uid, self.gid);
        DirectoryEntryPlus {
            inode: ino,
            generation: 0,
            kind: attr.kind,
            name: OsString::from(name),
            offset,
            attr,
            entry_ttl: self.ttl,
            attr_ttl: self.ttl,
        }
    }
}

impl Stream for ReaddirPlusStream {
    type Item = fuse3::Result<DirectoryEntryPlus>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        // The previous entry (if any) was accepted into the kernel buffer before this poll.
        this.last_yielded_ino = None;

        let cur = this.cursor;
        if cur == 0 {
            this.cursor = 1;
            let entry = this.entry_plus(this.snap.dir_ino, &this.snap.dir_meta, ".", 1);
            return Poll::Ready(Some(Ok(entry)));
        }
        if cur == 1 {
            this.cursor = 2;
            let entry = this.entry_plus(this.snap.parent_ino, &this.snap.parent_meta, "..", 2);
            return Poll::Ready(Some(Ok(entry)));
        }

        let idx = cur - 2;
        let Some(meta) = this.snap.items.get(idx) else {
            return Poll::Ready(None);
        };
        this.cursor = cur + 1;

        let child_path = match this.snap.dir_path.join_segment(meta.canonical_name.as_ref()) {
            Ok(p) => p,
            Err(_) => return Poll::Ready(Some(Err(Errno::from(libc::EINVAL)))),
        };
        let ino = this
            .inodes
            .lookup_or_insert(this.snap.dir_ino, child_path, meta);
        this.last_yielded_ino = Some(ino);

        let entry = this.entry_plus(ino, meta, meta.canonical_name.as_ref(), (idx as i64) + 3);
        Poll::Ready(Some(Ok(entry)))
    }
}

impl Drop for ReaddirPlusStream {
    fn drop(&mut self) {
        if let Some(ino) = self.last_yielded_ino.take() {
            self.inodes.forget(ino, 1);
        }
    }
}

/// Async inode-based FUSE3 filesystem backed by a lock-free `sharded_slab::Slab<OpenHandle>`
/// and a non-blocking `InodeTable`.
///
/// Raw `sharded_slab` keys (including `0`) are stored directly as FUSE `fh` because both file
/// opens (`open`/`create`) and directory opens (`opendir`) allocate unique slab keys, `fuse3`
/// already decodes `FUSE_GETATTR_FH` into `Option<u64>`, and `sharded_slab`'s generation counter
/// rejects stale/duplicate releases in O(1).
pub(crate) struct FuseRawFs {
    root: Arc<dyn FsNode>,
    cancel: CancelToken,
    closed_signal: CancelToken,
    read_only: bool,
    uid: u32,
    gid: u32,
    ttl: Duration,
    inodes: Arc<InodeTable>,
    handles: Slab<OpenHandle>,
}

impl Drop for FuseRawFs {
    fn drop(&mut self) {
        self.closed_signal.cancel();
    }
}

impl FuseRawFs {
    pub(crate) fn new(
        root: Arc<dyn FsNode>,
        cancel: CancelToken,
        closed_signal: CancelToken,
        read_only: bool,
        uid: u32,
        gid: u32,
        ttl: Duration,
    ) -> Self {
        Self {
            root,
            cancel,
            closed_signal,
            read_only,
            uid,
            gid,
            ttl,
            inodes: Arc::new(InodeTable::new()),
            handles: Slab::new(),
        }
    }

    #[inline]
    fn io_ctx(&self) -> IoCtx {
        IoCtx::new(self.cancel.clone())
    }

    #[inline]
    fn alloc_fh(&self, handle: OpenHandle) -> fuse3::Result<u64> {
        self.handles
            .insert(handle)
            .map(|k| k as u64)
            .ok_or_else(|| Errno::from(libc::EMFILE))
    }

    #[inline]
    fn get_fh(&self, fh: u64) -> Option<OpenHandle> {
        let key = usize::try_from(fh).ok()?;
        self.handles.get(key).map(|entry| entry.clone())
    }

    #[inline]
    fn remove_fh(&self, fh: u64) {
        if let Ok(key) = usize::try_from(fh) {
            let _ = self.handles.remove(key);
        }
    }

    #[inline]
    fn meta_to_attr(&self, ino: Inode, meta: &NodeMeta) -> FileAttr {
        meta_to_attr_with(ino, meta, self.read_only, self.uid, self.gid)
    }

    #[inline]
    fn reply_attr(&self, ino: Inode, meta: &NodeMeta) -> ReplyAttr {
        ReplyAttr {
            ttl: self.ttl,
            attr: self.meta_to_attr(ino, meta),
        }
    }

    #[inline]
    fn reply_entry(&self, ino: Inode, meta: &NodeMeta) -> ReplyEntry {
        ReplyEntry {
            ttl: self.ttl,
            attr: self.meta_to_attr(ino, meta),
            generation: 0,
        }
    }

    fn resolve_child(&self, parent: Inode, name: &OsStr) -> fuse3::Result<VfsPath> {
        let parent_path = self
            .inodes
            .resolve_path(parent)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;
        join_segment_os(&parent_path, name)
    }

    async fn flush_handle(&self, fh: u64) -> fuse3::Result<()> {
        if let Some(OpenHandle::Mutable { handle, .. }) = self.get_fh(fh) {
            let ctx = self.io_ctx();
            handle.flush(&ctx).await.map_err(map_vfs_err)?;
        }
        Ok(())
    }

    async fn getattr_with_fallback(
        &self,
        inode: Inode,
        ctx: &IoCtx,
        fallback: NodeMeta,
    ) -> fuse3::Result<ReplyAttr> {
        let meta = if let Some(path) = self.inodes.resolve_path(inode) {
            match self.root.lookup(ctx, path.as_ref()).await {
                Ok(fresh) => fresh,
                Err(e) if e.kind() == VfsErrorKind::NotFound => fallback,
                Err(e) => return Err(map_vfs_err(e)),
            }
        } else {
            fallback
        };
        Ok(self.reply_attr(inode, &meta))
    }

    async fn delete_child(
        &self,
        parent: Inode,
        name: &OsStr,
        kind: DeleteKind,
    ) -> fuse3::Result<()> {
        if self.read_only {
            return Err(libc::EROFS.into());
        }
        let vp = self.resolve_child(parent, name)?;
        let ctx = self.io_ctx();
        self.root
            .delete(&ctx, vp.as_ref(), kind)
            .await
            .map_err(map_vfs_err)?;
        self.inodes.unlink_path(&vp);
        Ok(())
    }

    async fn load_dir_snapshot(
        &self,
        parent: Inode,
        fh: u64,
        offset: u64,
    ) -> fuse3::Result<Arc<DirSnapshot>> {
        let dir_handle = match self.get_fh(fh) {
            Some(OpenHandle::Dir(dir)) => Some(dir),
            _ => None,
        };

        if offset > 0
            && let Some(ref dir) = dir_handle
            && let Some(cached) = dir.snapshot.lock().as_ref().cloned()
        {
            return Ok(cached);
        }

        let dir_path = self
            .inodes
            .resolve_path(parent)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;
        let parent_ino = self.inodes.parent_ino(parent);
        let ctx = self.io_ctx();

        let dir_meta = self
            .root
            .lookup(&ctx, dir_path.as_ref())
            .await
            .map_err(map_vfs_err)?;
        let parent_meta = if let Some(parent_ref) = dir_path.as_ref().parent() {
            self.root
                .lookup(&ctx, parent_ref)
                .await
                .unwrap_or_else(|_| dir_meta.clone())
        } else {
            dir_meta.clone()
        };
        let items = self
            .root
            .list(&ctx, dir_path.as_ref(), None)
            .await
            .map_err(map_vfs_err)?;

        let snap = Arc::new(DirSnapshot {
            dir_path,
            dir_ino: parent,
            parent_ino,
            dir_meta,
            parent_meta,
            items,
        });
        if let Some(dir) = dir_handle {
            *dir.snapshot.lock() = Some(Arc::clone(&snap));
        }
        Ok(snap)
    }
}

impl Filesystem for FuseRawFs {
    async fn init(&self, _req: Request) -> fuse3::Result<ReplyInit> {
        Ok(ReplyInit::new(
            NonZeroU32::new(DEFAULT_MAX_WRITE).expect("non-zero max_write"),
        ))
    }

    async fn destroy(&self, _req: Request) {
        self.closed_signal.cancel();
    }

    async fn lookup(
        &self,
        _req: Request,
        parent: Inode,
        name: &OsStr,
    ) -> fuse3::Result<ReplyEntry> {
        let path = self.resolve_child(parent, name)?;
        let ctx = self.io_ctx();
        match self.root.lookup(&ctx, path.as_ref()).await {
            Ok(meta) => {
                let ino = self.inodes.lookup_or_insert(parent, path, &meta);
                Ok(self.reply_entry(ino, &meta))
            }
            Err(e) => {
                if e.kind() == VfsErrorKind::NotFound {
                    self.inodes.unlink_path(&path);
                }
                Err(map_vfs_err(e))
            }
        }
    }

    async fn forget(&self, _req: Request, inode: Inode, nlookup: u64) {
        self.inodes.forget(inode, nlookup);
    }

    async fn batch_forget(&self, _req: Request, inodes: &[(Inode, u64)]) {
        self.inodes.batch_forget(inodes);
    }

    async fn getattr(
        &self,
        _req: Request,
        inode: Inode,
        fh: Option<u64>,
        _flags: u32,
    ) -> fuse3::Result<ReplyAttr> {
        let ctx = self.io_ctx();
        if let Some(handle) = fh.and_then(|id| self.get_fh(id)) {
            match handle {
                OpenHandle::Mutable { handle, .. } => {
                    let meta = handle.current_meta(&ctx).await.map_err(map_vfs_err)?;
                    return Ok(self.reply_attr(inode, &meta));
                }
                OpenHandle::ReadPlan { meta, .. } => {
                    return self.getattr_with_fallback(inode, &ctx, meta).await;
                }
                OpenHandle::Dir(dir) => {
                    return self
                        .getattr_with_fallback(inode, &ctx, dir.open_meta.clone())
                        .await;
                }
            }
        }

        let meta = match self
            .inodes
            .resolve_attr_target(inode)
            .ok_or_else(|| Errno::from(libc::ENOENT))?
        {
            InodeAttrTarget::Linked(path) => {
                let m = self
                    .root
                    .lookup(&ctx, path.as_ref())
                    .await
                    .map_err(map_vfs_err)?;
                self.inodes.record_meta(inode, &m);
                m
            }
            InodeAttrTarget::UnlinkedMutable(handle) => {
                let m = handle.current_meta(&ctx).await.map_err(map_vfs_err)?;
                self.inodes.record_meta(inode, &m);
                m
            }
            InodeAttrTarget::UnlinkedCached(m) => m,
        };
        Ok(self.reply_attr(inode, &meta))
    }

    async fn setattr(
        &self,
        _req: Request,
        inode: Inode,
        fh: Option<u64>,
        set_attr: SetAttr,
    ) -> fuse3::Result<ReplyAttr> {
        if self.read_only {
            return Err(libc::EROFS.into());
        }
        let ctx = self.io_ctx();
        let mut_handle = fh
            .and_then(|id| self.get_fh(id))
            .and_then(|h| match h {
                OpenHandle::Mutable { handle, .. } => Some(handle),
                _ => None,
            })
            .or_else(|| match self.inodes.resolve_attr_target(inode) {
                Some(InodeAttrTarget::UnlinkedMutable(handle)) => Some(handle),
                _ => None,
            });
        let vfs_path = self.inodes.resolve_path(inode);

        if let Some(new_size) = set_attr.size {
            if let Some(h) = &mut_handle {
                h.set_len(&ctx, new_size).await.map_err(map_vfs_err)?;
            } else {
                let vp = vfs_path.as_ref().ok_or_else(|| Errno::from(libc::ENOENT))?;
                let (_, h) = self
                    .root
                    .open_mutable(&ctx, vp.as_ref(), CreateDisposition::OpenExisting, false)
                    .await
                    .map_err(map_vfs_err)?;
                h.set_len(&ctx, new_size).await.map_err(map_vfs_err)?;
            }
        }

        if set_attr.atime.is_some() || set_attr.mtime.is_some() || set_attr.mode.is_some() {
            let patch = BasicAttrPatch {
                created: None,
                modified: set_attr.mtime.map(fuse_ts_to_vfs),
                accessed: set_attr.atime.map(fuse_ts_to_vfs),
                readonly_attr: set_attr.mode.map(|m| (m & 0o222) == 0),
            };
            if let Some(h) = &mut_handle {
                h.set_basic_attrs(&ctx, patch).await.map_err(map_vfs_err)?;
            } else if let Some(vp) = &vfs_path {
                self.root
                    .set_basic_attrs(&ctx, vp.as_ref(), patch)
                    .await
                    .map_err(map_vfs_err)?;
            }
        }

        let meta = if let Some(h) = &mut_handle {
            h.current_meta(&ctx).await.map_err(map_vfs_err)?
        } else {
            let vp = vfs_path.as_ref().ok_or_else(|| Errno::from(libc::ENOENT))?;
            self.root
                .lookup(&ctx, vp.as_ref())
                .await
                .map_err(map_vfs_err)?
        };
        self.inodes.record_meta(inode, &meta);
        Ok(self.reply_attr(inode, &meta))
    }

    async fn opendir(
        &self,
        _req: Request,
        inode: Inode,
        _flags: u32,
    ) -> fuse3::Result<ReplyOpen> {
        let vp = self
            .inodes
            .resolve_path(inode)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;
        let ctx = self.io_ctx();
        let meta = self
            .root
            .lookup(&ctx, vp.as_ref())
            .await
            .map_err(map_vfs_err)?;
        if !meta.is_dir() {
            return Err(libc::ENOTDIR.into());
        }
        self.inodes.record_meta(inode, &meta);
        let fh = self.alloc_fh(OpenHandle::Dir(Arc::new(DirHandle {
            open_meta: meta,
            snapshot: Mutex::new(None),
        })))?;
        Ok(ReplyOpen { fh, flags: 0 })
    }

    async fn releasedir(
        &self,
        _req: Request,
        _inode: Inode,
        fh: u64,
        _flags: u32,
    ) -> fuse3::Result<()> {
        self.remove_fh(fh);
        Ok(())
    }

    async fn readdir<'a>(
        &'a self,
        _req: Request,
        parent: Inode,
        fh: u64,
        offset: i64,
    ) -> fuse3::Result<ReplyDirectory<impl Stream<Item = fuse3::Result<DirectoryEntry>> + Send + 'a>>
    {
        let skip = offset.max(0) as usize;
        let snap = self.load_dir_snapshot(parent, fh, skip as u64).await?;

        let mut entries =
            Vec::with_capacity(snap.items.len().saturating_add(2).saturating_sub(skip));
        if skip == 0 {
            entries.push(DirectoryEntry {
                inode: snap.dir_ino,
                kind: FileType::Directory,
                name: OsString::from("."),
                offset: 1,
            });
        }
        if skip <= 1 {
            entries.push(DirectoryEntry {
                inode: snap.parent_ino,
                kind: FileType::Directory,
                name: OsString::from(".."),
                offset: 2,
            });
        }
        let item_start = skip.saturating_sub(2);
        for (idx, meta) in snap.items.iter().enumerate().skip(item_start) {
            let kind = if meta.is_dir() {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            // Plain `readdir` does not increment kernel `nlookup`; avoid inserting into `InodeTable`.
            let ino = snap
                .dir_path
                .join_segment(meta.canonical_name.as_ref())
                .ok()
                .and_then(|p| self.inodes.existing_ino(&p))
                .unwrap_or_else(|| NodeKey::from_non_root(meta.key.as_u64()).as_u64());
            entries.push(DirectoryEntry {
                inode: ino,
                kind,
                name: OsString::from(meta.canonical_name.as_ref()),
                offset: (idx as i64) + 3,
            });
        }

        Ok(ReplyDirectory {
            entries: stream::iter(entries.into_iter().map(Ok)),
        })
    }

    async fn readdirplus<'a>(
        &'a self,
        _req: Request,
        parent: Inode,
        fh: u64,
        offset: u64,
        _lock_owner: u64,
    ) -> fuse3::Result<
        ReplyDirectoryPlus<impl Stream<Item = fuse3::Result<DirectoryEntryPlus>> + Send + 'a>,
    > {
        let snap = self.load_dir_snapshot(parent, fh, offset).await?;
        Ok(ReplyDirectoryPlus {
            entries: ReaddirPlusStream::new(
                Arc::clone(&self.inodes),
                snap,
                offset,
                self.ttl,
                self.uid,
                self.gid,
                self.read_only,
            ),
        })
    }

    async fn open(&self, _req: Request, inode: Inode, flags: u32) -> fuse3::Result<ReplyOpen> {
        let vp = self
            .inodes
            .resolve_path(inode)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;
        let ctx = self.io_ctx();
        let raw = flags as libc::c_int;
        let acc = raw & libc::O_ACCMODE;
        let wants_write =
            acc == libc::O_WRONLY || acc == libc::O_RDWR || (raw & libc::O_TRUNC) != 0;

        if wants_write {
            if self.read_only {
                return Err(libc::EROFS.into());
            }
            let disp = if (raw & libc::O_TRUNC) != 0 {
                CreateDisposition::TruncateExisting
            } else {
                CreateDisposition::OpenExisting
            };
            let (meta, boxed) = self
                .root
                .open_mutable(&ctx, vp.as_ref(), disp, acc == libc::O_RDWR)
                .await
                .map_err(map_vfs_err)?;
            let handle: Arc<dyn MutableBlobHandle> = Arc::from(boxed);
            self.inodes.record_meta(inode, &meta);
            self.inodes.record_mutable_handle(inode, &handle);
            let fh = self.alloc_fh(OpenHandle::Mutable {
                handle,
                append: (raw & libc::O_APPEND) != 0,
            })?;
            return Ok(ReplyOpen { fh, flags: 0 });
        }

        let (meta, plan) = self
            .root
            .open_read(&ctx, vp.as_ref())
            .await
            .map_err(map_vfs_err)?;
        self.inodes.record_meta(inode, &meta);
        let fh = self.alloc_fh(OpenHandle::ReadPlan { meta, plan })?;
        Ok(ReplyOpen { fh, flags: 0 })
    }

    async fn create(
        &self,
        _req: Request,
        parent: Inode,
        name: &OsStr,
        _mode: u32,
        flags: u32,
    ) -> fuse3::Result<ReplyCreated> {
        if self.read_only {
            return Err(libc::EROFS.into());
        }
        let vp = self.resolve_child(parent, name)?;
        let ctx = self.io_ctx();
        let raw = flags as libc::c_int;
        let disp = if (raw & libc::O_EXCL) != 0 {
            CreateDisposition::CreateNew
        } else if (raw & libc::O_TRUNC) != 0 {
            CreateDisposition::CreateOrTruncate
        } else {
            CreateDisposition::OpenOrCreate
        };
        let read_access = (raw & libc::O_ACCMODE) != libc::O_WRONLY;

        let (meta, boxed) = self
            .root
            .open_mutable(&ctx, vp.as_ref(), disp, read_access)
            .await
            .map_err(map_vfs_err)?;
        let handle: Arc<dyn MutableBlobHandle> = Arc::from(boxed);
        let fh = self.alloc_fh(OpenHandle::Mutable {
            handle: Arc::clone(&handle),
            append: (raw & libc::O_APPEND) != 0,
        })?;
        let ino = self.inodes.lookup_or_insert(parent, vp, &meta);
        self.inodes.record_meta(ino, &meta);
        self.inodes.record_mutable_handle(ino, &handle);
        Ok(ReplyCreated {
            ttl: self.ttl,
            attr: self.meta_to_attr(ino, &meta),
            generation: 0,
            fh,
            flags: 0,
        })
    }

    async fn read(
        &self,
        _req: Request,
        inode: Inode,
        fh: u64,
        offset: u64,
        size: u32,
    ) -> fuse3::Result<ReplyData> {
        let ctx = self.io_ctx();
        let data = match self.get_fh(fh) {
            Some(OpenHandle::Dir(_)) => return Err(libc::EISDIR.into()),
            Some(OpenHandle::ReadPlan { plan, .. }) => {
                BlobExecutor::read_owned(&plan, &ctx, offset, size as usize)
                    .await
                    .map_err(map_vfs_err)?
            }
            Some(OpenHandle::Mutable { handle, .. }) => handle
                .read_owned(&ctx, offset, size as usize)
                .await
                .map_err(map_vfs_err)?,
            None => {
                let vp = self
                    .inodes
                    .resolve_path(inode)
                    .ok_or_else(|| Errno::from(libc::EBADF))?;
                let (_, plan) = self
                    .root
                    .open_read(&ctx, vp.as_ref())
                    .await
                    .map_err(map_vfs_err)?;
                BlobExecutor::read_owned(&plan, &ctx, offset, size as usize)
                    .await
                    .map_err(map_vfs_err)?
            }
        };
        Ok(ReplyData {
            data: Bytes::from(data),
        })
    }

    async fn write(
        &self,
        _req: Request,
        _inode: Inode,
        fh: u64,
        offset: u64,
        data: &[u8],
        _write_flags: u32,
        _flags: u32,
    ) -> fuse3::Result<ReplyWrite> {
        if self.read_only {
            return Err(libc::EROFS.into());
        }
        let ctx = self.io_ctx();
        let (handle, append) = match self.get_fh(fh) {
            Some(OpenHandle::Mutable { handle, append }) => (handle, append),
            Some(OpenHandle::Dir(_)) => return Err(libc::EISDIR.into()),
            _ => return Err(libc::EBADF.into()),
        };
        let woff = if append {
            WriteOffset::Append
        } else {
            WriteOffset::At(offset)
        };
        let n = handle
            .write_owned(&ctx, woff, data.to_vec())
            .await
            .map_err(map_vfs_err)?;
        Ok(ReplyWrite {
            written: u32::try_from(n).unwrap_or(u32::MAX),
        })
    }

    async fn flush(
        &self,
        _req: Request,
        _inode: Inode,
        fh: u64,
        _lock_owner: u64,
    ) -> fuse3::Result<()> {
        self.flush_handle(fh).await
    }

    async fn fsync(
        &self,
        _req: Request,
        _inode: Inode,
        fh: u64,
        _datasync: bool,
    ) -> fuse3::Result<()> {
        self.flush_handle(fh).await
    }

    async fn release(
        &self,
        _req: Request,
        _inode: Inode,
        fh: u64,
        _flags: u32,
        _lock_owner: u64,
        flush: bool,
    ) -> fuse3::Result<()> {
        let flush_handle = flush.then(|| self.get_fh(fh)).flatten().and_then(|h| match h {
            OpenHandle::Mutable { handle, .. } => Some(handle),
            _ => None,
        });
        self.remove_fh(fh);
        if let Some(handle) = flush_handle {
            let ctx = self.io_ctx();
            let _ = handle.flush(&ctx).await;
        }
        Ok(())
    }

    async fn mkdir(
        &self,
        _req: Request,
        parent: Inode,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
    ) -> fuse3::Result<ReplyEntry> {
        if self.read_only {
            return Err(libc::EROFS.into());
        }
        let vp = self.resolve_child(parent, name)?;
        let ctx = self.io_ctx();
        let meta = self
            .root
            .create_dir(&ctx, vp.as_ref())
            .await
            .map_err(map_vfs_err)?;
        let ino = self.inodes.lookup_or_insert(parent, vp, &meta);
        Ok(self.reply_entry(ino, &meta))
    }

    async fn unlink(&self, _req: Request, parent: Inode, name: &OsStr) -> fuse3::Result<()> {
        self.delete_child(parent, name, DeleteKind::FileOnly).await
    }

    async fn rmdir(&self, _req: Request, parent: Inode, name: &OsStr) -> fuse3::Result<()> {
        self.delete_child(parent, name, DeleteKind::DirOnly).await
    }

    async fn rename(
        &self,
        req: Request,
        parent: Inode,
        name: &OsStr,
        new_parent: Inode,
        new_name: &OsStr,
    ) -> fuse3::Result<()> {
        self.rename2(req, parent, name, new_parent, new_name, 0).await
    }

    async fn rename2(
        &self,
        _req: Request,
        parent: Inode,
        name: &OsStr,
        new_parent: Inode,
        new_name: &OsStr,
        flags: u32,
    ) -> fuse3::Result<()> {
        if self.read_only {
            return Err(libc::EROFS.into());
        }
        if (flags & RENAME_EXCHANGE) != 0 || (flags & !RENAME_NOREPLACE) != 0 {
            return Err(libc::EINVAL.into());
        }
        let from = self.resolve_child(parent, name)?;
        let to = self.resolve_child(new_parent, new_name)?;
        let ctx = self.io_ctx();
        self.root
            .rename(&ctx, from.as_ref(), to.as_ref(), (flags & RENAME_NOREPLACE) == 0)
            .await
            .map_err(map_vfs_err)?;
        self.inodes.rename_path(&from, &to, new_parent);
        Ok(())
    }

    async fn statfs(&self, _req: Request, _inode: Inode) -> fuse3::Result<ReplyStatFs> {
        let ctx = self.io_ctx();
        let (total, free, avail) = match self.root.volume_space_hint(&ctx).await {
            Some(space) => (space.total_bytes, space.free_bytes, space.available_bytes),
            None => (
                DEFAULT_FALLBACK_TOTAL_BYTES,
                DEFAULT_FALLBACK_FREE_BYTES,
                DEFAULT_FALLBACK_FREE_BYTES,
            ),
        };
        let bsize = u64::from(DEFAULT_BLKSIZE);
        Ok(ReplyStatFs {
            blocks: total / bsize,
            bfree: free / bsize,
            bavail: avail / bsize,
            files: 1_000_000,
            ffree: 1_000_000,
            bsize: DEFAULT_BLKSIZE,
            namelen: 255,
            frsize: DEFAULT_BLKSIZE,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inode::ROOT_INO;
    use anymount_core::{BlobMeta, Timestamps};
    use futures_lite::StreamExt;

    fn dummy_dir_meta(name: &str, key: u64) -> NodeMeta {
        NodeMeta {
            key: NodeKey::from_non_root(key),
            canonical_name: Arc::from(name),
            kind: NodeKind::Tree,
            timestamps: Timestamps::default(),
            readonly_attr: false,
        }
    }

    fn dummy_file_meta(name: &str, key: u64, size: u64) -> NodeMeta {
        NodeMeta {
            key: NodeKey::from_non_root(key),
            canonical_name: Arc::from(name),
            kind: NodeKind::Blob(BlobMeta {
                size: Some(size),
                transform_hash: 0,
            }),
            timestamps: Timestamps::default(),
            readonly_attr: false,
        }
    }

    #[tokio::test]
    async fn readdirplus_stream_rolls_back_only_overflowed_boundary_entry() {
        let inodes = Arc::new(InodeTable::new());
        let snap = Arc::new(DirSnapshot {
            dir_path: VfsPath::root(),
            dir_ino: ROOT_INO,
            parent_ino: ROOT_INO,
            dir_meta: dummy_dir_meta("", 1),
            parent_meta: dummy_dir_meta("", 1),
            items: vec![
                dummy_file_meta("f0", 10, 10),
                dummy_file_meta("f1", 11, 20),
                dummy_file_meta("f2", 12, 30),
            ],
        });

        {
            let mut stream = ReaddirPlusStream::new(
                Arc::clone(&inodes),
                Arc::clone(&snap),
                0,
                Duration::ZERO,
                1000,
                1000,
                false,
            );
            assert_eq!(stream.next().await.unwrap().unwrap().name, OsString::from("."));
            assert_eq!(stream.next().await.unwrap().unwrap().name, OsString::from(".."));
            let e0 = stream.next().await.unwrap().unwrap();
            assert_eq!(e0.name, OsString::from("f0"));
            // Poll f1, then simulate `!dir_entry_fits` break by dropping `stream` immediately.
            let e1 = stream.next().await.unwrap().unwrap();
            assert_eq!(e1.name, OsString::from("f1"));
            assert_eq!(inodes.existing_ino(&VfsPath::parse_posix("/f0").unwrap()), Some(e0.inode));
            assert_eq!(inodes.existing_ino(&VfsPath::parse_posix("/f1").unwrap()), Some(e1.inode));
        }

        // f0 was accepted (nlookup == 1); f1 overflowed and was rolled back; f2 was never polled.
        assert!(inodes.existing_ino(&VfsPath::parse_posix("/f0").unwrap()).is_some());
        assert_eq!(inodes.existing_ino(&VfsPath::parse_posix("/f1").unwrap()), None);
        assert_eq!(inodes.existing_ino(&VfsPath::parse_posix("/f2").unwrap()), None);
    }
}
