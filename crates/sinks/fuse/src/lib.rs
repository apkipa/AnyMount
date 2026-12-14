//! Async Linux FUSE3 mount sink powered by `fuse3` (pure Rust, MIT, Tokio runtime,
//! unprivileged `fusermount3`, `#![forbid(unsafe_code)]`).
//!
//! - Uses `SinkExecModel::AsyncEventLoop` directly on `fuse3::raw::Filesystem` (inode-based),
//!   avoiding `fuse3::path::InodePathBridge`'s global `RwLock::write().await` held across async
//!   VFS calls and avoiding per-`read`/`write` path reconstruction.
//! - Keeps `FuseConfig` and `register()` cross-platform so TOML graphs
//!   containing `[sinks.<id>] type = "fuse"` validate and explain cleanly on every OS.

use std::path::PathBuf;

#[cfg(feature = "graph")]
fn default_fs_name() -> String {
    "anymount".to_string()
}

#[cfg(feature = "graph")]
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(deny_unknown_fields))]
pub struct FuseConfig {
    /// Target mount directory path on Linux (must exist; auto-created by caller if desired).
    pub mountpoint: PathBuf,
    /// Displayed filesystem source name (`fsname=...`).
    #[cfg_attr(feature = "graph", serde(default = "default_fs_name"))]
    pub fs_name: String,
    /// Optional forced read-only mount (auto-enabled whenever `root` is `Mutability::ReadOnly`).
    #[cfg_attr(feature = "graph", serde(default))]
    pub read_only: bool,
    /// Pass `allow_other` mount option (requires `user_allow_other` in `/etc/fuse.conf` for non-root).
    #[cfg_attr(feature = "graph", serde(default))]
    pub allow_other: bool,
    /// Default `true`: mounts without root privileges via `fusermount3`.
    #[cfg_attr(feature = "graph", serde(default = "default_true"))]
    pub unprivileged: bool,
    /// Allow mounting over a non-empty directory.
    #[cfg_attr(feature = "graph", serde(default))]
    pub nonempty: bool,
    /// Kernel entry/attribute cache TTL in milliseconds (default `0` for immediate cross-sink coherence).
    #[cfg_attr(feature = "graph", serde(default))]
    pub attr_ttl_ms: u64,
}

impl Default for FuseConfig {
    fn default() -> Self {
        Self {
            mountpoint: PathBuf::from("/mnt/anymount"),
            fs_name: "anymount".to_string(),
            read_only: false,
            allow_other: false,
            unprivileged: true,
            nonempty: false,
            attr_ttl_ms: 0,
        }
    }
}

#[cfg(feature = "graph")]
impl FuseConfig {
    pub fn from_table(
        sink_id: &str,
        params: &anymount_graph::toml::Table,
    ) -> Result<Self, anymount_graph::GraphError> {
        anymount_graph::deserialize_params(sink_id, params)
    }
}

#[cfg(target_os = "linux")]
mod linux_runtime {
    use super::FuseConfig;

    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};
    use std::fmt;
    use std::num::NonZeroU32;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::{Arc, Weak};
    use std::task::{Context, Poll};
    use std::time::Duration;

    use anymount_core::{
        BasicAttrPatch, BlobExecutor, BlobPlan, CancelToken, CancelledFuture, CreateDisposition,
        DeleteKind, FsNode, IoCtx, Mutability, MutableBlobHandle, NodeKey, NodeKind, NodeMeta,
        Timestamp, VfsError, VfsErrorKind, VfsPath, VfsResult, WriteOffset,
    };
    use bytes::Bytes;
    use fuse3::raw::prelude::*;
    use fuse3::raw::MountHandle;
    use fuse3::{Errno, Inode, MountOptions};
    use futures_lite::stream::{self, Stream};
    use parking_lot::{Mutex, RwLock};
    use sharded_slab::Slab;
    use tracing::info;

    const ROOT_INO: Inode = 1;
    const DEFAULT_BLKSIZE: u32 = 4096;
    const DEFAULT_MAX_WRITE: u32 = 1024 * 1024;
    const DEFAULT_FALLBACK_TOTAL_BYTES: u64 = 32 * 1024 * 1024 * 1024;
    const DEFAULT_FALLBACK_FREE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
    const RENAME_NOREPLACE: u32 = 1 << 0;
    const RENAME_EXCHANGE: u32 = 1 << 1;

    fn current_uid_gid() -> (u32, u32) {
        std::fs::metadata("/proc/self")
            .map(|m| (m.uid(), m.gid()))
            .unwrap_or((0, 0))
    }

    fn map_vfs_err(e: &VfsError) -> Errno {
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
        let (kind, size, nlink, perm) = match &meta.kind {
            NodeKind::Tree => {
                let p = if read_only || meta.readonly_attr {
                    0o555
                } else {
                    0o755
                };
                (FileType::Directory, 0u64, 2u32, p)
            }
            NodeKind::Blob(b) => {
                let p = if read_only || meta.readonly_attr {
                    0o444
                } else {
                    0o644
                };
                (FileType::RegularFile, b.size.unwrap_or(0), 1u32, p)
            }
        };
        let mtime = vfs_ts_to_fuse(meta.timestamps.modified);
        let atime = vfs_ts_to_fuse(meta.timestamps.accessed.or(meta.timestamps.modified));
        let ctime = vfs_ts_to_fuse(meta.timestamps.changed.or(meta.timestamps.modified));
        FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime,
            mtime,
            ctime,
            kind,
            perm,
            nlink,
            uid,
            gid,
            rdev: 0,
            blksize: DEFAULT_BLKSIZE,
        }
    }

    struct InodeEntry {
        /// Current canonical VFS path, or `None` once unlinked while still referenced (`nlookup > 0`).
        path: Option<VfsPath>,
        /// Parent inode used for `".."` entries (`ROOT_INO` for root).
        parent: Inode,
        /// Kernel lookup reference count (`+1` on `lookup`/`mkdir`/`create`/`readdirplus`, `-n` on `forget`).
        nlookup: u64,
        /// Whether this inode represents a directory (used to detect type flips and rewrite
        /// cached descendants on `rename`).
        is_dir: bool,
        /// Canonical non-root `NodeKey` observed when this inode was allocated (allows reusing
        /// collision-derived inodes for the same entity while allocating a new inode on external
        /// replacement or file<->dir type flips).
        origin_key: NodeKey,
        /// Lazily recorded metadata (populated on `open`/`opendir`/`create`/`setattr`, NOT on bare
        /// `lookup`/`readdirplus`), serving `getattr(inode, fh = None)` after `unlink-while-open`
        /// (Linux VFS `fstat(fd)` invokes `inode_operations.getattr` without `struct file *`).
        last_meta: Option<NodeMeta>,
        /// Non-owning links to open mutable handles on this inode so `fstat(fd)` / `setattr` on an
        /// unlinked-and-written file still reports its live size/timestamps even with multiple writers.
        active_mutables: Vec<Weak<dyn MutableBlobHandle>>,
    }

    enum InodeAttrTarget {
        Linked(VfsPath),
        UnlinkedMutable(Arc<dyn MutableBlobHandle>),
        UnlinkedCached(NodeMeta),
    }

    struct InodeTableInner {
        by_ino: HashMap<Inode, InodeEntry>,
        by_path: HashMap<VfsPath, Inode>,
    }

    /// Lightweight `Inode <-> VfsPath` table keyed primarily by `NodeKey` and protected by a
    /// synchronous `parking_lot::RwLock`.
    ///
    /// Critical invariants:
    /// - The lock is NEVER held across `.await` points: callers copy out an `Arc`-backed `VfsPath`
    ///   in nanoseconds, drop the guard, run async VFS I/O concurrently, and only re-acquire briefly
    ///   when updating refcounts or path mappings.
    /// - Hot file I/O (`read`/`write`/`flush`/`fsync`/`release`/`releasedir`) does not touch
    ///   `InodeTable` at all.
    /// - Non-root inodes default to `NodeKey::from_non_root(meta.key.as_u64())` so plain `readdir`
    ///   `d_ino` matches `lookup`/`stat` `st_ino` (and Dokany/WebDAV/BlockCache). The top-level
    ///   mount root is pinned to `ROOT_INO = 1` (`FUSE_ROOT_ID`).
    /// - Each `InodeEntry` stores its own full `VfsPath`, so `forget` on a parent directory never
    ///   invalidates any still-referenced child inode.
    struct InodeTable {
        inner: RwLock<InodeTableInner>,
    }

    impl InodeTable {
        fn new() -> Self {
            let mut by_ino = HashMap::new();
            let mut by_path = HashMap::new();
            by_ino.insert(
                ROOT_INO,
                InodeEntry {
                    path: Some(VfsPath::root()),
                    parent: ROOT_INO,
                    nlookup: 1,
                    is_dir: true,
                    origin_key: NodeKey::ROOT,
                    last_meta: None,
                    active_mutables: Vec::new(),
                },
            );
            by_path.insert(VfsPath::root(), ROOT_INO);
            Self {
                inner: RwLock::new(InodeTableInner { by_ino, by_path }),
            }
        }

        #[inline]
        fn resolve_path(&self, ino: Inode) -> Option<VfsPath> {
            self.inner
                .read()
                .by_ino
                .get(&ino)
                .and_then(|e| e.path.clone())
        }

        #[inline]
        fn parent_ino(&self, ino: Inode) -> Inode {
            self.inner
                .read()
                .by_ino
                .get(&ino)
                .map(|e| e.parent)
                .unwrap_or(ROOT_INO)
        }

        #[inline]
        fn existing_ino(&self, path: &VfsPath) -> Option<Inode> {
            self.inner.read().by_path.get(path).copied()
        }

        #[inline]
        fn resolve_attr_target(&self, ino: Inode) -> Option<InodeAttrTarget> {
            let inner = self.inner.read();
            let entry = inner.by_ino.get(&ino)?;
            if let Some(ref p) = entry.path {
                return Some(InodeAttrTarget::Linked(p.clone()));
            }
            if let Some(handle) = entry.active_mutables.iter().rev().find_map(Weak::upgrade) {
                return Some(InodeAttrTarget::UnlinkedMutable(handle));
            }
            entry.last_meta.clone().map(InodeAttrTarget::UnlinkedCached)
        }

        #[inline]
        fn record_meta(&self, ino: Inode, meta: &NodeMeta) {
            if let Some(entry) = self.inner.write().by_ino.get_mut(&ino) {
                entry.last_meta = Some(meta.clone());
            }
        }

        #[inline]
        fn record_mutable_handle(&self, ino: Inode, handle: &Arc<dyn MutableBlobHandle>) {
            if let Some(entry) = self.inner.write().by_ino.get_mut(&ino) {
                entry.active_mutables.retain(|w| w.strong_count() > 0);
                entry.active_mutables.push(Arc::downgrade(handle));
            }
        }

        /// Returns the FUSE inode for `path` (derived from `meta.key`), creating a new entry if
        /// absent and incrementing `nlookup` by 1 (matching `lookup`/`mkdir`/`create`/`readdirplus`).
        ///
        /// If `path` already maps to an older inode whose file type (`is_dir`) or underlying
        /// `origin_key` changed (e.g. external replacement or file<->dir flip), the old inode is
        /// detached from `by_path` (kept in `by_ino` until kernel `FORGET`) and a distinct fresh
        /// inode is assigned so the kernel cleanly invalidates the stale dentry.
        fn lookup_or_insert(&self, parent: Inode, path: VfsPath, meta: &NodeMeta) -> Inode {
            if path.is_root() {
                return ROOT_INO;
            }
            let is_dir = meta.is_dir();
            let preferred = NodeKey::from_non_root(meta.key.as_u64());

            let mut inner = self.inner.write();
            if let Some(&old_ino) = inner.by_path.get(&path)
                && let Some(old_entry) = inner.by_ino.get_mut(&old_ino)
            {
                if old_ino != ROOT_INO
                    && old_entry.is_dir == is_dir
                    && old_entry.origin_key == preferred
                {
                    old_entry.parent = parent;
                    old_entry.nlookup = old_entry.nlookup.saturating_add(1);
                    return old_ino;
                }
                // Entity changed (file<->dir flip or externally replaced NodeKey): detach old
                // inode from `by_path` while preserving it in `by_ino` until kernel `FORGET`.
                if old_ino != ROOT_INO {
                    old_entry.path = None;
                }
                inner.by_path.remove(&path);
            }

            let mut candidate = preferred;
            let mut salt = 1u64;
            while inner.by_ino.contains_key(&candidate.as_u64()) {
                candidate = preferred.derive(salt);
                salt = salt.wrapping_add(1);
            }
            let ino = candidate.as_u64();
            inner.by_path.insert(path.clone(), ino);
            inner.by_ino.insert(
                ino,
                InodeEntry {
                    path: Some(path),
                    parent,
                    nlookup: 1,
                    is_dir,
                    origin_key: preferred,
                    last_meta: None,
                    active_mutables: Vec::new(),
                },
            );
            ino
        }

        fn unlink_path(&self, path: &VfsPath) {
            let mut inner = self.inner.write();
            Self::unlink_path_locked(&mut inner, path);
        }

        fn unlink_path_locked(inner: &mut InodeTableInner, path: &VfsPath) {
            if path.is_root() {
                return;
            }
            if let Some(ino) = inner.by_path.remove(path)
                && ino != ROOT_INO
                && let Some(entry) = inner.by_ino.get_mut(&ino)
            {
                // Keep in `by_ino` with `path = None` until kernel `FORGET` drops `nlookup` to 0.
                entry.path = None;
            }
        }

        fn rename_path(&self, from: &VfsPath, to: &VfsPath, new_parent: Inode) {
            if from == to {
                return;
            }
            let mut inner = self.inner.write();
            Self::unlink_path_locked(&mut inner, to);

            let Some(moved_ino) = inner.by_path.remove(from) else {
                return;
            };
            let is_dir = if let Some(entry) = inner.by_ino.get_mut(&moved_ino) {
                entry.path = Some(to.clone());
                entry.parent = new_parent;
                entry.is_dir
            } else {
                false
            };
            inner.by_path.insert(to.clone(), moved_ino);

            if is_dir {
                let descendants: Vec<(VfsPath, VfsPath, Inode)> = inner
                    .by_path
                    .iter()
                    .filter_map(|(p, &child_ino)| {
                        let rel = p.as_ref().strip_prefix(from.as_ref())?;
                        if rel.is_root() {
                            return None;
                        }
                        let new_p = to.as_ref().join(rel);
                        Some((p.clone(), new_p, child_ino))
                    })
                    .collect();

                for (old_p, new_p, child_ino) in descendants {
                    inner.by_path.remove(&old_p);
                    if let Some(entry) = inner.by_ino.get_mut(&child_ino) {
                        entry.path = Some(new_p.clone());
                    }
                    inner.by_path.insert(new_p, child_ino);
                }
            }
        }

        fn forget(&self, ino: Inode, nlookup: u64) {
            if ino == ROOT_INO || nlookup == 0 {
                return;
            }
            let mut inner = self.inner.write();
            Self::forget_locked(&mut inner, ino, nlookup);
        }

        fn batch_forget(&self, inodes: &[(Inode, u64)]) {
            let mut inner = self.inner.write();
            for &(ino, nlookup) in inodes {
                if ino != ROOT_INO && nlookup > 0 {
                    Self::forget_locked(&mut inner, ino, nlookup);
                }
            }
        }

        fn forget_locked(inner: &mut InodeTableInner, ino: Inode, nlookup: u64) {
            let evict = match inner.by_ino.get_mut(&ino) {
                Some(entry) => {
                    entry.nlookup = entry.nlookup.saturating_sub(nlookup);
                    entry.nlookup == 0
                }
                None => false,
            };
            if evict
                && let Some(entry) = inner.by_ino.remove(&ino)
                && let Some(path) = entry.path
                && inner.by_path.get(&path) == Some(&ino)
            {
                inner.by_path.remove(&path);
            }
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
    /// `fuse3`'s `handle_readdirplus` polls entries until `dir_entry_fits` returns `false`, then
    /// breaks and drops the stream. To match the exact set of entries written to the kernel reply:
    /// - `"."` and `".."` never increment `nlookup` (matching Linux `fuse_direntplus_link`).
    /// - Real child entries increment `nlookup` lazily when yielded and record `last_yielded_ino`.
    /// - Once `poll_next` is called again (or reaches EOF), the previous entry is known to have
    ///   fit in the reply buffer, so `last_yielded_ino` is cleared.
    /// - When dropped while `last_yielded_ino` is `Some(ino)`, that single boundary entry did NOT
    ///   fit in `max_size`, so `Drop` rolls back its lookup count via `inodes.forget(ino, 1)`.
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
                let attr = meta_to_attr_with(
                    this.snap.dir_ino,
                    &this.snap.dir_meta,
                    this.read_only,
                    this.uid,
                    this.gid,
                );
                return Poll::Ready(Some(Ok(DirectoryEntryPlus {
                    inode: this.snap.dir_ino,
                    generation: 0,
                    kind: FileType::Directory,
                    name: OsString::from("."),
                    offset: 1,
                    attr,
                    entry_ttl: this.ttl,
                    attr_ttl: this.ttl,
                })));
            }
            if cur == 1 {
                this.cursor = 2;
                let attr = meta_to_attr_with(
                    this.snap.parent_ino,
                    &this.snap.parent_meta,
                    this.read_only,
                    this.uid,
                    this.gid,
                );
                return Poll::Ready(Some(Ok(DirectoryEntryPlus {
                    inode: this.snap.parent_ino,
                    generation: 0,
                    kind: FileType::Directory,
                    name: OsString::from(".."),
                    offset: 2,
                    attr,
                    entry_ttl: this.ttl,
                    attr_ttl: this.ttl,
                })));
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

            let attr = meta_to_attr_with(ino, meta, this.read_only, this.uid, this.gid);
            Poll::Ready(Some(Ok(DirectoryEntryPlus {
                inode: ino,
                generation: 0,
                kind: attr.kind,
                name: OsString::from(meta.canonical_name.as_ref()),
                offset: (idx as i64) + 3,
                attr,
                entry_ttl: this.ttl,
                attr_ttl: this.ttl,
            })))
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
    /// Why raw `sharded_slab` keys (including `0`) are stored directly as FUSE `fh` without a
    /// `0` sentinel or `RESERVED_BITS`:
    /// - Both file opens (`open` / `create`) AND directory opens (`opendir`) allocate a unique
    ///   slab key (`OpenHandle::Dir` for directories, freed in `releasedir`), so a directory's
    ///   `fh` can never collide with a file handle at key `0` during `fstat(dir_fd)` (`getattr`).
    /// - Kernel `FUSE_GETATTR_FH` / `FATTR_FH` is already decoded into `fh: Option<u64>` by
    ///   `fuse3`; when `fh` is `None`, `getattr`/`setattr` never touch or allocate in `handles`.
    /// - `release` / `releasedir` call non-blocking `Slab::remove`; `sharded_slab`'s generation
    ///   counter rejects stale/duplicate releases in O(1), and dropping `FuseRawFs` on session
    ///   shutdown reclaims every remaining handle automatically.
    struct FuseRawFs {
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
                handle.flush(&ctx).await.map_err(|e| map_vfs_err(&e))?;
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
                    Err(e) => return Err(map_vfs_err(&e)),
                }
            } else {
                fallback
            };
            Ok(ReplyAttr {
                ttl: self.ttl,
                attr: self.meta_to_attr(inode, &meta),
            })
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
                .map_err(|e| map_vfs_err(&e))?;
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
                .map_err(|e| map_vfs_err(&e))?;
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
                .map_err(|e| map_vfs_err(&e))?;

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
                    Ok(ReplyEntry {
                        ttl: self.ttl,
                        attr: self.meta_to_attr(ino, &meta),
                        generation: 0,
                    })
                }
                Err(e) => {
                    if e.kind() == VfsErrorKind::NotFound {
                        self.inodes.unlink_path(&path);
                    }
                    Err(map_vfs_err(&e))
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
            if let Some(fh_val) = fh {
                match self.get_fh(fh_val) {
                    Some(OpenHandle::Mutable { handle, .. }) => {
                        let meta = handle
                            .current_meta(&ctx)
                            .await
                            .map_err(|e| map_vfs_err(&e))?;
                        return Ok(ReplyAttr {
                            ttl: self.ttl,
                            attr: self.meta_to_attr(inode, &meta),
                        });
                    }
                    Some(OpenHandle::ReadPlan { meta, .. }) => {
                        return self.getattr_with_fallback(inode, &ctx, meta).await;
                    }
                    Some(OpenHandle::Dir(dir)) => {
                        return self
                            .getattr_with_fallback(inode, &ctx, dir.open_meta.clone())
                            .await;
                    }
                    None => {}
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
                        .map_err(|e| map_vfs_err(&e))?;
                    self.inodes.record_meta(inode, &m);
                    m
                }
                InodeAttrTarget::UnlinkedMutable(handle) => {
                    let m = handle
                        .current_meta(&ctx)
                        .await
                        .map_err(|e| map_vfs_err(&e))?;
                    self.inodes.record_meta(inode, &m);
                    m
                }
                InodeAttrTarget::UnlinkedCached(m) => m,
            };
            Ok(ReplyAttr {
                ttl: self.ttl,
                attr: self.meta_to_attr(inode, &meta),
            })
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
                    h.set_len(&ctx, new_size).await.map_err(|e| map_vfs_err(&e))?;
                } else {
                    let vp = vfs_path.as_ref().ok_or_else(|| Errno::from(libc::ENOENT))?;
                    let (_, h) = self
                        .root
                        .open_mutable(&ctx, vp.as_ref(), CreateDisposition::OpenExisting, false)
                        .await
                        .map_err(|e| map_vfs_err(&e))?;
                    h.set_len(&ctx, new_size).await.map_err(|e| map_vfs_err(&e))?;
                }
            }

            let has_patch =
                set_attr.atime.is_some() || set_attr.mtime.is_some() || set_attr.mode.is_some();
            if has_patch {
                let patch = BasicAttrPatch {
                    created: None,
                    modified: set_attr.mtime.map(fuse_ts_to_vfs),
                    accessed: set_attr.atime.map(fuse_ts_to_vfs),
                    readonly_attr: set_attr.mode.map(|m| (m & 0o222) == 0),
                };
                if let Some(h) = &mut_handle {
                    h.set_basic_attrs(&ctx, patch)
                        .await
                        .map_err(|e| map_vfs_err(&e))?;
                } else if let Some(vp) = &vfs_path {
                    self.root
                        .set_basic_attrs(&ctx, vp.as_ref(), patch)
                        .await
                        .map_err(|e| map_vfs_err(&e))?;
                }
            }

            let meta = if let Some(h) = &mut_handle {
                h.current_meta(&ctx).await.map_err(|e| map_vfs_err(&e))?
            } else {
                let vp = vfs_path.as_ref().ok_or_else(|| Errno::from(libc::ENOENT))?;
                self.root
                    .lookup(&ctx, vp.as_ref())
                    .await
                    .map_err(|e| map_vfs_err(&e))?
            };
            self.inodes.record_meta(inode, &meta);
            Ok(ReplyAttr {
                ttl: self.ttl,
                attr: self.meta_to_attr(inode, &meta),
            })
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
                .map_err(|e| map_vfs_err(&e))?;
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

            let mut entries = Vec::with_capacity(snap.items.len().saturating_add(2).saturating_sub(skip));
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
                // Plain `readdir` does not increment kernel `nlookup`, so avoid inserting zero-ref
                // entries into `InodeTable`; reuse an existing inode if already looked up.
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
                let read_access = acc == libc::O_RDWR;
                let append = (raw & libc::O_APPEND) != 0;
                let (meta, boxed) = self
                    .root
                    .open_mutable(&ctx, vp.as_ref(), disp, read_access)
                    .await
                    .map_err(|e| map_vfs_err(&e))?;
                let handle: Arc<dyn MutableBlobHandle> = Arc::from(boxed);
                self.inodes.record_meta(inode, &meta);
                self.inodes.record_mutable_handle(inode, &handle);
                let fh = self.alloc_fh(OpenHandle::Mutable { handle, append })?;
                return Ok(ReplyOpen { fh, flags: 0 });
            }

            let (meta, plan) = self
                .root
                .open_read(&ctx, vp.as_ref())
                .await
                .map_err(|e| map_vfs_err(&e))?;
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
            let acc = raw & libc::O_ACCMODE;
            let disp = if (raw & libc::O_EXCL) != 0 {
                CreateDisposition::CreateNew
            } else if (raw & libc::O_TRUNC) != 0 {
                CreateDisposition::CreateOrTruncate
            } else {
                CreateDisposition::OpenOrCreate
            };
            let read_access = acc != libc::O_WRONLY;
            let append = (raw & libc::O_APPEND) != 0;

            let (meta, boxed) = self
                .root
                .open_mutable(&ctx, vp.as_ref(), disp, read_access)
                .await
                .map_err(|e| map_vfs_err(&e))?;
            let handle: Arc<dyn MutableBlobHandle> = Arc::from(boxed);
            let fh = self.alloc_fh(OpenHandle::Mutable {
                handle: Arc::clone(&handle),
                append,
            })?;
            let ino = self.inodes.lookup_or_insert(parent, vp, &meta);
            self.inodes.record_meta(ino, &meta);
            self.inodes.record_mutable_handle(ino, &handle);
            let attr = self.meta_to_attr(ino, &meta);
            Ok(ReplyCreated {
                ttl: self.ttl,
                attr,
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
            if let Some(handle) = self.get_fh(fh) {
                match handle {
                    OpenHandle::Dir(_) => return Err(libc::EISDIR.into()),
                    OpenHandle::ReadPlan { plan, .. } => {
                        let data = BlobExecutor::read_owned(&plan, &ctx, offset, size as usize)
                            .await
                            .map_err(|e| map_vfs_err(&e))?;
                        return Ok(ReplyData {
                            data: Bytes::from(data),
                        });
                    }
                    OpenHandle::Mutable { handle, .. } => {
                        let data = handle
                            .read_owned(&ctx, offset, size as usize)
                            .await
                            .map_err(|e| map_vfs_err(&e))?;
                        return Ok(ReplyData {
                            data: Bytes::from(data),
                        });
                    }
                }
            }

            let vp = self
                .inodes
                .resolve_path(inode)
                .ok_or_else(|| Errno::from(libc::EBADF))?;
            let (_, plan) = self
                .root
                .open_read(&ctx, vp.as_ref())
                .await
                .map_err(|e| map_vfs_err(&e))?;
            let data = BlobExecutor::read_owned(&plan, &ctx, offset, size as usize)
                .await
                .map_err(|e| map_vfs_err(&e))?;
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
                .map_err(|e| map_vfs_err(&e))?;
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
            let flush_handle = if flush {
                match self.get_fh(fh) {
                    Some(OpenHandle::Mutable { handle, .. }) => Some(handle),
                    _ => None,
                }
            } else {
                None
            };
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
                .map_err(|e| map_vfs_err(&e))?;
            let ino = self.inodes.lookup_or_insert(parent, vp, &meta);
            Ok(ReplyEntry {
                ttl: self.ttl,
                attr: self.meta_to_attr(ino, &meta),
                generation: 0,
            })
        }

        async fn unlink(
            &self,
            _req: Request,
            parent: Inode,
            name: &OsStr,
        ) -> fuse3::Result<()> {
            self.delete_child(parent, name, DeleteKind::FileOnly).await
        }

        async fn rmdir(
            &self,
            _req: Request,
            parent: Inode,
            name: &OsStr,
        ) -> fuse3::Result<()> {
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
            let replace = (flags & RENAME_NOREPLACE) == 0;
            let from = self.resolve_child(parent, name)?;
            let to = self.resolve_child(new_parent, new_name)?;
            let ctx = self.io_ctx();
            self.root
                .rename(&ctx, from.as_ref(), to.as_ref(), replace)
                .await
                .map_err(|e| map_vfs_err(&e))?;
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

    pub struct RunningFuse {
        mountpoint: PathBuf,
        cancel: CancelToken,
        closed_signal: CancelToken,
        handle: Option<MountHandle>,
    }

    impl fmt::Debug for RunningFuse {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("RunningFuse")
                .field("mountpoint", &self.mountpoint)
                .field("mounted", &self.handle.is_some())
                .finish()
        }
    }

    impl RunningFuse {
        pub fn mount_point(&self) -> &Path {
            &self.mountpoint
        }

        /// Returns `true` once the FUSE3 volume has been unmounted (internally or via external
        /// `fusermount3 -u`).
        pub fn is_closed(&self) -> bool {
            self.closed_signal.is_cancelled()
        }

        /// Resolves when the FUSE3 volume unmounts (internally or externally).
        pub fn closed(&self) -> CancelledFuture {
            self.closed_signal.cancelled()
        }

        /// Cancels in-flight VFS operations and cleanly unmounts the FUSE3 mountpoint.
        pub async fn unmount(mut self) -> VfsResult<()> {
            self.cancel.cancel();
            if let Some(handle) = self.handle.take() {
                if self.closed_signal.is_cancelled() {
                    // Already unmounted externally (`FUSE_DESTROY` / `ENODEV`); just drain the
                    // exiting session task instead of invoking `fusermount3 -u` a second time.
                    handle.await.map_err(|e| {
                        VfsError::new(VfsErrorKind::Io, format!("FUSE session error: {e}"))
                    })?;
                } else {
                    handle.unmount().await.map_err(|e| {
                        VfsError::new(VfsErrorKind::Io, format!("FUSE unmount failed: {e}"))
                    })?;
                    self.closed_signal.cancel();
                }
                info!(mountpoint = %self.mountpoint.display(), "FUSE3 sink unmounted");
            } else {
                self.closed_signal.cancel();
            }
            Ok(())
        }
    }

    impl Drop for RunningFuse {
        fn drop(&mut self) {
            self.cancel.cancel();
            self.closed_signal.cancel();
            // `MountHandle::drop` spawns an async unmount task automatically when dropped.
        }
    }

    #[derive(Debug, Clone, Copy)]
    pub struct FuseSink;

    impl FuseSink {
        pub async fn start(
            root: Arc<dyn FsNode>,
            cfg: FuseConfig,
            cancel: CancelToken,
        ) -> VfsResult<RunningFuse> {
            let caps = root.capabilities();
            let read_only = cfg.read_only || caps.mutability == Mutability::ReadOnly;
            let (uid, gid) = current_uid_gid();

            let mut opts = MountOptions::default();
            opts.fs_name(&cfg.fs_name)
                .uid(uid)
                .gid(gid)
                .read_only(read_only)
                .allow_other(cfg.allow_other)
                .nonempty(cfg.nonempty);

            let closed_signal = CancelToken::new();
            let fs = FuseRawFs {
                root,
                cancel: cancel.clone(),
                closed_signal: closed_signal.clone(),
                read_only,
                uid,
                gid,
                ttl: Duration::from_millis(cfg.attr_ttl_ms),
                inodes: Arc::new(InodeTable::new()),
                handles: Slab::new(),
            };

            let session = Session::new(opts);
            let handle = if cfg.unprivileged {
                session
                    .mount_with_unprivileged(fs, &cfg.mountpoint)
                    .await
            } else {
                session.mount(fs, &cfg.mountpoint).await
            }
            .map_err(|e| {
                VfsError::new(
                    VfsErrorKind::BackendUnavailable,
                    format!("FUSE3 mount at '{}' failed: {e}", cfg.mountpoint.display()),
                )
            })?;

            info!(
                mountpoint = %cfg.mountpoint.display(),
                read_only,
                unprivileged = cfg.unprivileged,
                "FUSE3 sink mounted"
            );

            Ok(RunningFuse {
                mountpoint: cfg.mountpoint,
                cancel,
                closed_signal,
                handle: Some(handle),
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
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

        #[test]
        fn inode_table_uses_node_key_handles_type_flips_and_preserves_children_on_parent_forget() {
            let tbl = InodeTable::new();
            let ma = dummy_dir_meta("a", 0x100);
            let msub = dummy_dir_meta("sub", 0x200);
            let mf = dummy_file_meta("f.txt", 0x300, 12);

            // Root always pins to `ROOT_INO = 1` even if an operator derived its `NodeKey`.
            assert_eq!(
                tbl.lookup_or_insert(ROOT_INO, VfsPath::root(), &dummy_dir_meta("", 0x9999)),
                ROOT_INO
            );

            let dir_a = tbl.lookup_or_insert(ROOT_INO, VfsPath::parse_posix("/a").unwrap(), &ma);
            assert_eq!(dir_a, 0x100);
            let dir_sub =
                tbl.lookup_or_insert(dir_a, VfsPath::parse_posix("/a/sub").unwrap(), &msub);
            assert_eq!(dir_sub, 0x200);
            let file_f = tbl.lookup_or_insert(
                dir_sub,
                VfsPath::parse_posix("/a/sub/f.txt").unwrap(),
                &mf,
            );
            assert_eq!(file_f, 0x300);

            // Bare `lookup_or_insert` does NOT retain `NodeMeta` until explicitly opened/recorded.
            assert!(tbl.inner.read().by_ino.get(&file_f).unwrap().last_meta.is_none());

            // Forgetting an intermediate directory must NOT break resolving a live child.
            tbl.forget(dir_sub, 1);
            assert_eq!(tbl.resolve_path(dir_sub), None);
            assert_eq!(
                tbl.resolve_path(file_f).unwrap().as_ref().as_str(),
                "a/sub/f.txt"
            );

            // Renaming `/a` -> `/b` updates `/a` and every cached descendant under `/a`.
            tbl.rename_path(
                &VfsPath::parse_posix("/a").unwrap(),
                &VfsPath::parse_posix("/b").unwrap(),
                ROOT_INO,
            );
            assert_eq!(tbl.resolve_path(dir_a).unwrap().as_ref().as_str(), "b");
            assert_eq!(
                tbl.resolve_path(file_f).unwrap().as_ref().as_str(),
                "b/sub/f.txt"
            );

            // External file->dir type flip at the same path even with the SAME `NodeKey` must
            // detach old inode and allocate a distinct new inode (reused on subsequent lookups).
            let p_f = VfsPath::parse_posix("/b/sub/f.txt").unwrap();
            let dir_f_same_key = dummy_dir_meta("f.txt", 0x300);
            let ino_flipped = tbl.lookup_or_insert(dir_a, p_f.clone(), &dir_f_same_key);
            assert_ne!(ino_flipped, file_f);
            assert_eq!(tbl.resolve_path(file_f), None);
            assert_eq!(
                tbl.lookup_or_insert(dir_a, p_f.clone(), &dir_f_same_key),
                ino_flipped
            );
            tbl.forget(file_f, 1);
            assert_eq!(tbl.existing_ino(&p_f), Some(ino_flipped));

            // External replacement with a new `NodeKey` switches inode cleanly to the new `NodeKey`.
            let mf_new = dummy_file_meta("f.txt", 0x400, 99);
            let ino_replaced = tbl.lookup_or_insert(dir_a, p_f.clone(), &mf_new);
            assert_eq!(ino_replaced, 0x400);
            assert_eq!(tbl.resolve_path(ino_flipped), None);
            tbl.forget(ino_flipped, 2);
            assert_eq!(tbl.existing_ino(&p_f), Some(ino_replaced));

            // Unlink on root is a strict no-op.
            tbl.unlink_path(&VfsPath::root());
            assert_eq!(tbl.existing_ino(&VfsPath::root()), Some(ROOT_INO));
        }

        #[tokio::test]
        async fn readdirplus_stream_rolls_back_only_overflowed_boundary_entry() {
            let inodes = Arc::new(InodeTable::new());
            let items = vec![
                dummy_file_meta("f0", 10, 10),
                dummy_file_meta("f1", 11, 20),
                dummy_file_meta("f2", 12, 30),
            ];
            let snap = Arc::new(DirSnapshot {
                dir_path: VfsPath::root(),
                dir_ino: ROOT_INO,
                parent_ino: ROOT_INO,
                dir_meta: dummy_dir_meta("", 1),
                parent_meta: dummy_dir_meta("", 1),
                items,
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
                let e_dot = stream.next().await.unwrap().unwrap();
                assert_eq!(e_dot.name, OsString::from("."));
                let e_dotdot = stream.next().await.unwrap().unwrap();
                assert_eq!(e_dotdot.name, OsString::from(".."));
                let e0 = stream.next().await.unwrap().unwrap();
                assert_eq!(e0.name, OsString::from("f0"));
                // Poll f1, then simulate `!dir_entry_fits` break by dropping `stream` immediately.
                let e1 = stream.next().await.unwrap().unwrap();
                assert_eq!(e1.name, OsString::from("f1"));
                assert_eq!(inodes.existing_ino(&VfsPath::parse_posix("/f0").unwrap()), Some(e0.inode));
                assert_eq!(inodes.existing_ino(&VfsPath::parse_posix("/f1").unwrap()), Some(e1.inode));
            }

            // f0 was accepted (kept with nlookup == 1); f1 overflowed and was rolled back; f2 was
            // never polled so it was never inserted into `InodeTable`.
            assert!(inodes.existing_ino(&VfsPath::parse_posix("/f0").unwrap()).is_some());
            assert_eq!(inodes.existing_ino(&VfsPath::parse_posix("/f1").unwrap()), None);
            assert_eq!(inodes.existing_ino(&VfsPath::parse_posix("/f2").unwrap()), None);
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_runtime::{FuseSink, RunningFuse};

#[cfg(feature = "graph")]
mod graph_binding {
    use super::*;
    use anymount_core::SinkExecModel;
    use anymount_graph::{GraphError, GraphRegistry, SinkFactory, toml};

    #[derive(Debug)]
    struct FuseSinkFactory;

    impl SinkFactory for FuseSinkFactory {
        fn kind(&self) -> &str {
            "fuse"
        }

        fn exec_model(&self) -> SinkExecModel {
            SinkExecModel::AsyncEventLoop
        }

        fn validate(&self, sink_id: &str, params: &toml::Table) -> Result<(), GraphError> {
            let p = FuseConfig::from_table(sink_id, params)?;
            if p.mountpoint.as_os_str().is_empty() {
                return Err(GraphError::InvalidParam {
                    id: sink_id.to_string(),
                    detail: "fuse.mountpoint must not be empty".to_string(),
                });
            }
            Ok(())
        }
    }

    /// Register the `"fuse"` sink factory into `registry`.
    pub fn register(registry: &mut GraphRegistry) {
        registry.register_sink(FuseSinkFactory);
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;
