#[cfg(windows)]
mod nt_io;
#[cfg(unix)]
mod unix_io;

#[cfg(windows)]
pub use nt_io::IocpReactor;

use std::fmt;
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(any(windows, unix))]
use std::sync::Weak;

#[cfg(any(windows, unix))]
use parking_lot::Mutex;
#[cfg(any(windows, unix))]
use weak_table::WeakValueHashMap;

use anymount_core::{
    BasicAttrPatch, BlobPlan, Capabilities, CaseSemantics, CreateDisposition, DeleteKind, FsNode,
    IoCtx, LogicalRange, MaybeAsync, Mutability, MutableBlobHandle, NodeKey, NodeMeta,
    SinkExecModel, VfsError, VfsErrorKind, VfsPathRef, VfsResult, VolumeSpace,
};
#[cfg(windows)]
use anymount_core::{BlobMeta, NodeKind, ReadIntoOut, Timestamp, Timestamps, WriteOffset};

#[cfg(unix)]
use rustix::fs::{Mode, OFlags};
#[cfg(unix)]
use unix_io::{
    UnixAsyncLeaf, UnixFileIdentity, UnixMutableHandle, UnixSyncLeaf, stat_to_node_meta,
    unix_check_deletable, unix_create_dir, unix_delete, unix_fstat, unix_list_dir, unix_lookup,
    unix_open_mutable_fd, unix_open_path, unix_open_root, unix_rename, unix_set_basic_attrs_path,
    unix_statvfs,
};

#[cfg(windows)]
use nt_io::{
    NT_ACCESS_ATTR_READ, NT_ACCESS_ATTR_WRITE, NT_ACCESS_LIST, NT_ATTR_DIR,
    NT_ATTR_NORMAL, NT_ATTR_READONLY, NT_CREATE_NEW, NT_OPEN_EXISTING, NT_OPT_DIR, NT_OPT_NON_DIR,
    NtIocpLeaf, NtSyncLeaf, OwnedNtHandle, nt_access_for_delete, nt_access_for_mkdir,
    nt_access_for_open, nt_delete_posix, nt_disposition_from_create, nt_flush_buffers,
    nt_list_directory, nt_open_path, nt_open_root, nt_query_basic_info, nt_query_file_id_128,
    nt_query_standard_info, nt_rename_posix, nt_set_basic_attrs, nt_set_end_of_file,
};

#[derive(Debug, Clone)]
pub struct LocalConfig {
    pub root: PathBuf,
    pub scope_tag: u64,
    pub writable: bool,
    /// Default `false` (follow OS native symlink/junction semantics in 1 syscall).
    /// Set `true` when exposing a local directory to untrusted remote clients (e.g. WebDAV/NFS)
    /// to pass `OBJ_DONT_REPARSE` and reject any intermediate/final symlink or junction in 1 syscall.
    pub block_symlinks: bool,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct OsFileIdentity {
    vol_or_dev: u64,
    id_lo: u64,
    id_hi: u64,
}

#[cfg(windows)]
impl OsFileIdentity {
    fn to_node_key(self, seed: NodeKey) -> NodeKey {
        seed.derive(self.vol_or_dev)
            .derive_pair(self.id_lo, self.id_hi)
    }
}

/// Compile-time bound local filesystem source (`SyncThreadPool -> SyncLocal`, `AsyncEventLoop -> AsyncLocal`).
/// - Windows: pure native `ntdll!Nt*` APIs + IOCP Proactor (zero `std::fs` / Win32 `CreateFileW` / `MAX_PATH` / TOCTOU).
/// - Linux/Unix: pure-safe `rustix` syscalls (`openat` / Linux `openat2(RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH)`, `pread`/`pwrite`, `fstat`, `fstatvfs`, `renameat2(NOREPLACE)`, FUSE Passthrough `BorrowedFd`).
#[derive(Clone)]
pub struct LocalSource {
    cfg: Arc<LocalConfig>,
    seed: NodeKey,
    #[cfg(windows)]
    root_handle: Arc<OwnedNtHandle>,
    #[cfg(unix)]
    root_fd: Arc<OwnedFd>,
    driver: Arc<LocalDriver>,
}

enum LocalDriver {
    Sync {
        #[cfg(windows)]
        active_reads: Mutex<WeakValueHashMap<OsFileIdentity, Weak<NtSyncLeaf>>>,
        #[cfg(unix)]
        active_reads: Mutex<WeakValueHashMap<UnixFileIdentity, Weak<UnixSyncLeaf>>>,
    },
    #[cfg(windows)]
    AsyncIocp {
        reactor: Arc<IocpReactor>,
        active_reads: Mutex<WeakValueHashMap<OsFileIdentity, Weak<NtIocpLeaf>>>,
    },
    #[cfg(unix)]
    AsyncUnix {
        active_reads: Mutex<WeakValueHashMap<UnixFileIdentity, Weak<UnixSyncLeaf>>>,
    },
}

impl fmt::Debug for LocalSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalSource")
            .field("root", &self.cfg.root)
            .field("writable", &self.cfg.writable)
            .field(
                "mode",
                &match self.driver.as_ref() {
                    LocalDriver::Sync { .. } => {
                        if cfg!(windows) {
                            "NtSync"
                        } else {
                            "UnixSync"
                        }
                    }
                    #[cfg(windows)]
                    LocalDriver::AsyncIocp { .. } => "NtAsyncIocp",
                    #[cfg(unix)]
                    LocalDriver::AsyncUnix { .. } => "UnixAsyncPool",
                },
            )
            .finish()
    }
}

impl LocalSource {
    pub fn bind(
        cfg: LocalConfig,
        exec_model: SinkExecModel,
        #[cfg(windows)] iocp: Option<Arc<IocpReactor>>,
    ) -> VfsResult<Self> {
        let seed = NodeKey::ROOT_SEED.derive(cfg.scope_tag);

        #[cfg(windows)]
        let root_handle = nt_open_root(&cfg.root)?;
        #[cfg(unix)]
        let root_fd = unix_open_root(&cfg.root)?;

        let driver = match exec_model {
            SinkExecModel::SyncThreadPool => LocalDriver::Sync {
                #[cfg(windows)]
                active_reads: Mutex::new(WeakValueHashMap::new()),
                #[cfg(unix)]
                active_reads: Mutex::new(WeakValueHashMap::new()),
            },
            SinkExecModel::AsyncEventLoop => {
                #[cfg(windows)]
                {
                    let reactor = match iocp {
                        Some(r) => r,
                        None => IocpReactor::new()?,
                    };
                    LocalDriver::AsyncIocp {
                        reactor,
                        active_reads: Mutex::new(WeakValueHashMap::new()),
                    }
                }
                #[cfg(unix)]
                {
                    LocalDriver::AsyncUnix {
                        active_reads: Mutex::new(WeakValueHashMap::new()),
                    }
                }
                #[cfg(not(any(windows, unix)))]
                {
                    LocalDriver::Sync {}
                }
            }
        };

        Ok(Self {
            cfg: Arc::new(cfg),
            seed,
            #[cfg(windows)]
            root_handle,
            #[cfg(unix)]
            root_fd,
            driver: Arc::new(driver),
        })
    }

    fn is_async(&self) -> bool {
        !matches!(self.driver.as_ref(), LocalDriver::Sync { .. })
    }

    fn spawn_meta<T, F>(&self, work: F) -> MaybeAsync<T>
    where
        T: Send + 'static,
        F: FnOnce(&Self) -> T + Send + 'static,
    {
        let this = self.clone();
        MaybeAsync::pending(blocking::unblock(move || work(&this)))
    }

    #[cfg(windows)]
    fn query_meta_from_handle(
        &self,
        handle: &OwnedNtHandle,
        name: Arc<str>,
        path: VfsPathRef<'_>,
    ) -> VfsResult<(NodeMeta, Option<OsFileIdentity>)> {
        let id = nt_query_file_id_128(handle)
            .map(|(vol, lo, hi)| OsFileIdentity {
                vol_or_dev: vol,
                id_lo: lo,
                id_hi: hi,
            })
            .ok();

        let key = if path.is_root() {
            NodeKey::ROOT
        } else if let Some(fid) = id {
            fid.to_node_key(self.seed)
        } else {
            self.seed.derive_bytes(path.as_str().as_bytes())
        };

        let meta = nt_query_node_meta(handle, name, key)?;
        Ok((meta, id))
    }

    fn lookup_sync(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> VfsResult<NodeMeta> {
        ctx.cancel.check()?;
        #[cfg(windows)]
        {
            let h = nt_open_path(
                &self.root_handle,
                path,
                NT_ACCESS_ATTR_READ,
                NT_OPEN_EXISTING,
                0,
                NT_ATTR_NORMAL,
                self.cfg.block_symlinks,
            )?;
            let name: Arc<str> = Arc::from(path.file_name().unwrap_or(""));
            let (meta, _) = self.query_meta_from_handle(&h, name, path)?;
            Ok(meta)
        }
        #[cfg(unix)]
        {
            unix_lookup(&self.root_fd, path, self.seed, self.cfg.block_symlinks)
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = path;
            Err(VfsError::new(
                VfsErrorKind::Unsupported,
                "local driver not compiled on this target",
            ))
        }
    }

    fn list_sync(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> VfsResult<Vec<NodeMeta>> {
        ctx.cancel.check()?;
        #[cfg(windows)]
        {
            let dir_handle = nt_open_path(
                &self.root_handle,
                path,
                NT_ACCESS_LIST,
                NT_OPEN_EXISTING,
                NT_OPT_DIR,
                NT_ATTR_NORMAL,
                self.cfg.block_symlinks,
            )?;
            let raw_entries = nt_list_directory(&dir_handle, ctx, limit)?;
            let vol = nt_query_file_id_128(&dir_handle).map(|(v, _, _)| v).unwrap_or(0);

            let mut out = Vec::with_capacity(raw_entries.len());
            for entry in raw_entries {
                let id = OsFileIdentity {
                    vol_or_dev: vol,
                    id_lo: entry.file_id,
                    id_hi: 0,
                };
                let key = if entry.file_id != 0 {
                    id.to_node_key(self.seed)
                } else {
                    self.seed.derive_bytes(entry.name.as_bytes())
                };
                let kind = if entry.is_dir {
                    NodeKind::Tree
                } else {
                    NodeKind::Blob(BlobMeta {
                        size: Some(entry.size),
                        transform_hash: 0,
                    })
                };
                out.push(NodeMeta {
                    key,
                    canonical_name: entry.name,
                    kind,
                    timestamps: entry.timestamps,
                    readonly_attr: entry.readonly_attr,
                });
            }
            Ok(out)
        }
        #[cfg(unix)]
        {
            unix_list_dir(
                &self.root_fd,
                path,
                ctx,
                limit,
                self.seed,
                self.cfg.block_symlinks,
            )
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (path, limit);
            Err(VfsError::new(
                VfsErrorKind::Unsupported,
                "local driver not compiled on this target",
            ))
        }
    }

    fn open_read_sync(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> VfsResult<(NodeMeta, BlobPlan)> {
        ctx.cancel.check()?;
        #[cfg(windows)]
        {
            let handle = nt_open_path(
                &self.root_handle,
                path,
                nt_access_for_open(true, false),
                NT_OPEN_EXISTING,
                NT_OPT_NON_DIR,
                NT_ATTR_NORMAL,
                self.cfg.block_symlinks,
            )?;
            let name: Arc<str> = Arc::from(path.file_name().unwrap_or(""));
            let (node_meta, id) = self.query_meta_from_handle(&handle, name, path)?;
            if node_meta.is_dir() {
                return Err(VfsError::new(
                    VfsErrorKind::IsADirectory,
                    format!("cannot open_read directory: {path}"),
                ));
            }

            let plan = match self.driver.as_ref() {
                LocalDriver::Sync { active_reads } => {
                    let leaf = if let Some(fid) = id {
                        let mut map = active_reads.lock();
                        if let Some(existing) = map.get(&fid) {
                            existing
                        } else {
                            let created = Arc::new(NtSyncLeaf::new(handle));
                            map.insert(fid, Arc::clone(&created));
                            created
                        }
                    } else {
                        Arc::new(NtSyncLeaf::new(handle))
                    };
                    BlobPlan::from_sync_leaf(leaf, LogicalRange::FULL_LIVE)
                }
                LocalDriver::AsyncIocp {
                    reactor,
                    active_reads,
                } => {
                    let leaf = if let Some(fid) = id {
                        let mut map = active_reads.lock();
                        if let Some(existing) = map.get(&fid) {
                            existing
                        } else {
                            let created = Arc::new(NtIocpLeaf::new(handle, reactor)?);
                            map.insert(fid, Arc::clone(&created));
                            created
                        }
                    } else {
                        Arc::new(NtIocpLeaf::new(handle, reactor)?)
                    };
                    BlobPlan::from_async_leaf(leaf, LogicalRange::FULL_LIVE)
                }
            };
            Ok((node_meta, plan))
        }
        #[cfg(unix)]
        {
            let fd = unix_open_path(
                &self.root_fd,
                path,
                OFlags::RDONLY,
                Mode::empty(),
                self.cfg.block_symlinks,
            )?;
            let st = unix_fstat(&fd)?;
            let name: Arc<str> = Arc::from(path.file_name().unwrap_or(""));
            let (node_meta, id) = stat_to_node_meta(&st, name, self.seed, path.is_root());
            if node_meta.is_dir() {
                return Err(VfsError::new(
                    VfsErrorKind::IsADirectory,
                    format!("cannot open_read directory: {path}"),
                ));
            }
            let plan = match self.driver.as_ref() {
                LocalDriver::Sync { active_reads } => {
                    let leaf = {
                        let mut map = active_reads.lock();
                        if let Some(existing) = map.get(&id) {
                            existing
                        } else {
                            let created = Arc::new(UnixSyncLeaf::new(fd));
                            map.insert(id, Arc::clone(&created));
                            created
                        }
                    };
                    BlobPlan::from_sync_leaf(leaf, LogicalRange::FULL_LIVE)
                }
                LocalDriver::AsyncUnix { active_reads } => {
                    let sync_leaf = {
                        let mut map = active_reads.lock();
                        if let Some(existing) = map.get(&id) {
                            existing
                        } else {
                            let created = Arc::new(UnixSyncLeaf::new(fd));
                            map.insert(id, Arc::clone(&created));
                            created
                        }
                    };
                    let async_leaf = Arc::new(UnixAsyncLeaf::new(sync_leaf));
                    BlobPlan::from_async_leaf(async_leaf, LogicalRange::FULL_LIVE)
                }
            };
            Ok((node_meta, plan))
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = path;
            Err(VfsError::new(
                VfsErrorKind::Unsupported,
                "local driver not compiled on this target",
            ))
        }
    }

    fn open_mutable_sync(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        disposition: CreateDisposition,
        read_access: bool,
    ) -> VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)> {
        ctx.cancel.check()?;
        if !self.cfg.writable {
            return Err(VfsError::read_only("local source is read-only"));
        }
        #[cfg(windows)]
        {
            let nt_disp = nt_disposition_from_create(disposition);
            let handle = nt_open_path(
                &self.root_handle,
                path,
                nt_access_for_open(read_access, true),
                nt_disp,
                NT_OPT_NON_DIR,
                NT_ATTR_NORMAL,
                self.cfg.block_symlinks,
            )?;
            let name: Arc<str> = Arc::from(path.file_name().unwrap_or(""));
            let (meta, _) = self.query_meta_from_handle(&handle, Arc::clone(&name), path)?;
            let key = meta.key;

            let leaf = match self.driver.as_ref() {
                LocalDriver::Sync { .. } => NtMutableLeaf::Sync(NtSyncLeaf::new(handle)),
                LocalDriver::AsyncIocp { reactor, .. } => {
                    NtMutableLeaf::Async(NtIocpLeaf::new(handle, reactor)?)
                }
            };
            let boxed: Box<dyn MutableBlobHandle> = Box::new(NtMutableHandle { leaf, name, key });
            Ok((meta, boxed))
        }
        #[cfg(unix)]
        {
            let fd = unix_open_mutable_fd(
                &self.root_fd,
                path,
                disposition,
                read_access,
                self.cfg.block_symlinks,
            )?;
            let st = unix_fstat(&fd)?;
            let name: Arc<str> = Arc::from(path.file_name().unwrap_or(""));
            let (meta, _) = stat_to_node_meta(&st, Arc::clone(&name), self.seed, path.is_root());
            if meta.is_dir() {
                return Err(VfsError::new(
                    VfsErrorKind::IsADirectory,
                    format!("cannot open_mutable directory: {path}"),
                ));
            }
            let key = meta.key;
            let boxed: Box<dyn MutableBlobHandle> =
                Box::new(UnixMutableHandle::new(fd, self.is_async(), name, key));
            Ok((meta, boxed))
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (path, disposition, read_access);
            Err(VfsError::new(
                VfsErrorKind::Unsupported,
                "local driver not compiled on this target",
            ))
        }
    }
}

#[cfg(windows)]
fn nt_query_node_meta(
    handle: &OwnedNtHandle,
    name: Arc<str>,
    key: NodeKey,
) -> VfsResult<NodeMeta> {
    let basic = nt_query_basic_info(handle)?;
    let std_info = nt_query_standard_info(handle)?;
    let kind = if std_info.Directory {
        NodeKind::Tree
    } else {
        NodeKind::Blob(BlobMeta {
            size: Some(std_info.EndOfFile.max(0) as u64),
            transform_hash: 0,
        })
    };
    Ok(NodeMeta {
        key,
        canonical_name: name,
        kind,
        timestamps: Timestamps {
            created: Timestamp::from_windows_filetime_i64(basic.CreationTime),
            modified: Timestamp::from_windows_filetime_i64(basic.LastWriteTime),
            accessed: Timestamp::from_windows_filetime_i64(basic.LastAccessTime),
            changed: Timestamp::from_windows_filetime_i64(basic.ChangeTime),
        },
        readonly_attr: (basic.FileAttributes & NT_ATTR_READONLY) != 0,
    })
}

#[cfg(windows)]
enum NtMutableLeaf {
    Sync(NtSyncLeaf),
    Async(NtIocpLeaf),
}

#[cfg(windows)]
struct NtMutableHandle {
    leaf: NtMutableLeaf,
    name: Arc<str>,
    key: NodeKey,
}

#[cfg(windows)]
impl NtMutableHandle {
    fn run_handle_op<T, F>(&self, ctx: &IoCtx, op: F) -> MaybeAsync<VfsResult<T>>
    where
        T: Send + 'static,
        F: FnOnce(&OwnedNtHandle) -> VfsResult<T> + Send + 'static,
    {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        match &self.leaf {
            NtMutableLeaf::Sync(l) => MaybeAsync::ready(op(l.handle())),
            NtMutableLeaf::Async(l) => {
                let h = Arc::clone(l.handle());
                MaybeAsync::pending(blocking::unblock(move || op(&h)))
            }
        }
    }
}

#[cfg(windows)]
impl MutableBlobHandle for NtMutableHandle {
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        use anymount_core::{AsyncBlobLeaf, SyncBlobLeaf};
        match &self.leaf {
            NtMutableLeaf::Sync(l) => Ok(ReadIntoOut::Filled(l.read_at(ctx, offset, dst)?)),
            NtMutableLeaf::Async(l) => match l.read_at(ctx, offset, dst.len()).try_into_ready() {
                Ok(Ok(bytes)) => {
                    let n = bytes.len().min(dst.len());
                    dst[..n].copy_from_slice(&bytes[..n]);
                    Ok(ReadIntoOut::Filled(n))
                }
                Ok(Err(e)) => Err(e),
                Err(fut) => Ok(ReadIntoOut::Pending(fut)),
            },
        }
    }

    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>> {
        use anymount_core::{AsyncBlobLeaf, SyncBlobLeaf};
        match &self.leaf {
            NtMutableLeaf::Sync(l) => {
                let mut buf = vec![0u8; len];
                match l.read_at(ctx, offset, &mut buf) {
                    Ok(n) => {
                        buf.truncate(n);
                        MaybeAsync::ready(Ok(buf))
                    }
                    Err(e) => MaybeAsync::ready(Err(e)),
                }
            }
            NtMutableLeaf::Async(l) => l.read_at(ctx, offset, len),
        }
    }

    fn write_slice(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: &[u8],
    ) -> MaybeAsync<VfsResult<usize>> {
        match &self.leaf {
            NtMutableLeaf::Sync(l) => MaybeAsync::ready(l.write_sync(ctx, offset, data)),
            NtMutableLeaf::Async(l) => l.write_async(ctx, offset, data.to_vec()),
        }
    }

    fn write_owned(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: Vec<u8>,
    ) -> MaybeAsync<VfsResult<usize>> {
        match &self.leaf {
            NtMutableLeaf::Sync(l) => MaybeAsync::ready(l.write_sync(ctx, offset, &data)),
            NtMutableLeaf::Async(l) => l.write_async(ctx, offset, data),
        }
    }

    fn set_len(&self, ctx: &IoCtx, new_len: u64) -> MaybeAsync<VfsResult<()>> {
        self.run_handle_op(ctx, move |h| nt_set_end_of_file(h, new_len))
    }

    fn flush(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<()>> {
        self.run_handle_op(ctx, nt_flush_buffers)
    }

    fn current_meta(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<NodeMeta>> {
        let name = Arc::clone(&self.name);
        let key = self.key;
        self.run_handle_op(ctx, move |h| nt_query_node_meta(h, name, key))
    }

    fn set_basic_attrs(&self, ctx: &IoCtx, patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>> {
        self.run_handle_op(ctx, move |h| nt_set_basic_attrs(h, patch))
    }
}

impl FsNode for LocalSource {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            mutability: if self.cfg.writable {
                Mutability::Writable
            } else {
                Mutability::ReadOnly
            },
            case_semantics: if cfg!(windows) {
                CaseSemantics::CaseInsensitive
            } else {
                CaseSemantics::CaseSensitive
            },
        }
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if !self.is_async() {
            return MaybeAsync::ready(self.lookup_sync(ctx, path));
        }
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        self.spawn_meta(move |this| this.lookup_sync(&ctx, path.as_ref()))
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        if !self.is_async() {
            return MaybeAsync::ready(self.list_sync(ctx, path, limit));
        }
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        self.spawn_meta(move |this| this.list_sync(&ctx, path.as_ref(), limit))
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        if !self.is_async() {
            return MaybeAsync::ready(self.open_read_sync(ctx, path));
        }
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        self.spawn_meta(move |this| this.open_read_sync(&ctx, path.as_ref()))
    }

    fn volume_space_hint(&self, _ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        #[cfg(unix)]
        {
            if !self.is_async() {
                MaybeAsync::ready(unix_statvfs(&self.root_fd))
            } else {
                self.spawn_meta(|this| unix_statvfs(&this.root_fd))
            }
        }
        #[cfg(not(unix))]
        {
            MaybeAsync::ready(None)
        }
    }

    fn open_mutable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        disposition: CreateDisposition,
        read_access: bool,
    ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)>> {
        if !self.cfg.writable {
            return MaybeAsync::ready(Err(VfsError::read_only("local source is read-only")));
        }
        if !self.is_async() {
            return MaybeAsync::ready(self.open_mutable_sync(ctx, path, disposition, read_access));
        }
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        self.spawn_meta(move |this| {
            this.open_mutable_sync(&ctx, path.as_ref(), disposition, read_access)
        })
    }

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if !self.cfg.writable {
            return MaybeAsync::ready(Err(VfsError::read_only("local source is read-only")));
        }
        let work = move |this: &Self, ctx: &IoCtx, path: VfsPathRef<'_>| {
            ctx.cancel.check()?;
            if path.is_root() {
                return Err(VfsError::new(
                    VfsErrorKind::AlreadyExists,
                    "root directory already exists",
                ));
            }
            #[cfg(windows)]
            {
                let name = path.file_name().unwrap_or("");
                let dir_h = nt_open_path(
                    &this.root_handle,
                    path,
                    nt_access_for_mkdir(),
                    NT_CREATE_NEW,
                    NT_OPT_DIR,
                    NT_ATTR_DIR,
                    this.cfg.block_symlinks,
                )?;
                let (meta, _) = this.query_meta_from_handle(&dir_h, Arc::from(name), path)?;
                Ok(meta)
            }
            #[cfg(unix)]
            {
                unix_create_dir(&this.root_fd, path, this.seed, this.cfg.block_symlinks)
            }
            #[cfg(not(any(windows, unix)))]
            {
                let _ = (this, path);
                Err(VfsError::new(VfsErrorKind::Unsupported, "unsupported target"))
            }
        };
        if !self.is_async() {
            return MaybeAsync::ready(work(self, ctx, path));
        }
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        self.spawn_meta(move |this| work(this, &ctx, path.as_ref()))
    }

    fn check_deletable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        if !self.cfg.writable {
            return MaybeAsync::ready(Err(VfsError::read_only("local source is read-only")));
        }
        let work = move |this: &Self, ctx: &IoCtx, path: VfsPathRef<'_>| {
            ctx.cancel.check()?;
            if path.is_root() {
                return Err(VfsError::new(VfsErrorKind::Busy, "cannot delete root"));
            }
            #[cfg(windows)]
            {
                let h = nt_open_path(
                    &this.root_handle,
                    path,
                    NT_ACCESS_LIST,
                    NT_OPEN_EXISTING,
                    0,
                    NT_ATTR_NORMAL,
                    this.cfg.block_symlinks,
                )?;
                let std_info = nt_query_standard_info(&h)?;
                match (std_info.Directory, kind) {
                    (false, DeleteKind::DirOnly) => {
                        Err(VfsError::new(VfsErrorKind::NotADirectory, "not a dir"))
                    }
                    (true, DeleteKind::FileOnly) => {
                        Err(VfsError::new(VfsErrorKind::IsADirectory, "is a dir"))
                    }
                    (true, _) => {
                        let entries = nt_list_directory(&h, ctx, Some(1))?;
                        if !entries.is_empty() {
                            Err(VfsError::new(
                                VfsErrorKind::DirectoryNotEmpty,
                                "directory not empty",
                            ))
                        } else {
                            Ok(())
                        }
                    }
                    (false, _) => Ok(()),
                }
            }
            #[cfg(unix)]
            {
                unix_check_deletable(&this.root_fd, path, kind, ctx, this.cfg.block_symlinks)
            }
            #[cfg(not(any(windows, unix)))]
            {
                let _ = (this, path, kind);
                Err(VfsError::new(VfsErrorKind::Unsupported, "unsupported target"))
            }
        };
        if !self.is_async() {
            return MaybeAsync::ready(work(self, ctx, path));
        }
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        self.spawn_meta(move |this| work(this, &ctx, path.as_ref()))
    }

    fn delete(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        if !self.cfg.writable {
            return MaybeAsync::ready(Err(VfsError::read_only("local source is read-only")));
        }
        let work = move |this: &Self, ctx: &IoCtx, path: VfsPathRef<'_>| {
            ctx.cancel.check()?;
            if path.is_root() {
                return Err(VfsError::new(VfsErrorKind::Busy, "cannot delete root"));
            }
            #[cfg(windows)]
            {
                let extra_opt = match kind {
                    DeleteKind::Any => 0,
                    DeleteKind::FileOnly => NT_OPT_NON_DIR,
                    DeleteKind::DirOnly => NT_OPT_DIR,
                };
                let h = nt_open_path(
                    &this.root_handle,
                    path,
                    nt_access_for_delete(),
                    NT_OPEN_EXISTING,
                    extra_opt,
                    NT_ATTR_NORMAL,
                    this.cfg.block_symlinks,
                )?;
                nt_delete_posix(&h)
            }
            #[cfg(unix)]
            {
                unix_delete(&this.root_fd, path, kind, this.cfg.block_symlinks)
            }
            #[cfg(not(any(windows, unix)))]
            {
                let _ = (this, path, kind);
                Err(VfsError::new(VfsErrorKind::Unsupported, "unsupported target"))
            }
        };
        if !self.is_async() {
            return MaybeAsync::ready(work(self, ctx, path));
        }
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        self.spawn_meta(move |this| work(this, &ctx, path.as_ref()))
    }

    fn rename(
        &self,
        ctx: &IoCtx,
        from: VfsPathRef<'_>,
        to: VfsPathRef<'_>,
        replace_if_exists: bool,
    ) -> MaybeAsync<VfsResult<()>> {
        if !self.cfg.writable {
            return MaybeAsync::ready(Err(VfsError::read_only("local source is read-only")));
        }
        let work = move |this: &Self, ctx: &IoCtx, from: VfsPathRef<'_>, to: VfsPathRef<'_>| {
            ctx.cancel.check()?;
            if from.is_root() || to.is_root() {
                return Err(VfsError::new(VfsErrorKind::Busy, "cannot rename root"));
            }
            #[cfg(windows)]
            {
                let src_h = nt_open_path(
                    &this.root_handle,
                    from,
                    nt_access_for_delete(),
                    NT_OPEN_EXISTING,
                    0,
                    NT_ATTR_NORMAL,
                    this.cfg.block_symlinks,
                )?;
                let dst_name = to
                    .file_name()
                    .ok_or_else(|| VfsError::invalid_path("rename destination has no name"))?;
                if dst_name.contains('\\') {
                    return Err(VfsError::invalid_path("NT path segment cannot contain '\\'"));
                }
                let dst_parent_path = to.parent().unwrap_or(VfsPathRef::ROOT);
                let dst_parent = if dst_parent_path.is_root() {
                    Arc::clone(&this.root_handle)
                } else {
                    nt_open_path(
                        &this.root_handle,
                        dst_parent_path,
                        NT_ACCESS_LIST,
                        NT_OPEN_EXISTING,
                        NT_OPT_DIR,
                        NT_ATTR_NORMAL,
                        this.cfg.block_symlinks,
                    )
                    .map_err(|e| {
                        if e.kind() == VfsErrorKind::NotFound {
                            VfsError::new(
                                VfsErrorKind::ParentNotFound,
                                format!("rename parent not found: {dst_parent_path}"),
                            )
                        } else {
                            e
                        }
                    })?
                };
                nt_rename_posix(&src_h, &dst_parent, dst_name, replace_if_exists)
            }
            #[cfg(unix)]
            {
                unix_rename(
                    &this.root_fd,
                    from,
                    to,
                    replace_if_exists,
                    this.cfg.block_symlinks,
                )
            }
            #[cfg(not(any(windows, unix)))]
            {
                let _ = (this, from, to, replace_if_exists);
                Err(VfsError::new(VfsErrorKind::Unsupported, "unsupported target"))
            }
        };
        if !self.is_async() {
            return MaybeAsync::ready(work(self, ctx, from, to));
        }
        let ctx = ctx.clone();
        let from = from.to_owned_path();
        let to = to.to_owned_path();
        self.spawn_meta(move |this| work(this, &ctx, from.as_ref(), to.as_ref()))
    }

    fn set_basic_attrs(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        patch: BasicAttrPatch,
    ) -> MaybeAsync<VfsResult<()>> {
        if !self.cfg.writable {
            return MaybeAsync::ready(Err(VfsError::read_only("local source is read-only")));
        }
        let work = move |this: &Self, ctx: &IoCtx, path: VfsPathRef<'_>| {
            ctx.cancel.check()?;
            #[cfg(windows)]
            {
                let h = nt_open_path(
                    &this.root_handle,
                    path,
                    NT_ACCESS_ATTR_WRITE,
                    NT_OPEN_EXISTING,
                    0,
                    NT_ATTR_NORMAL,
                    this.cfg.block_symlinks,
                )?;
                nt_set_basic_attrs(&h, patch)
            }
            #[cfg(unix)]
            {
                unix_set_basic_attrs_path(&this.root_fd, path, patch, this.cfg.block_symlinks)
            }
            #[cfg(not(any(windows, unix)))]
            {
                let _ = (this, path, patch);
                Err(VfsError::new(VfsErrorKind::Unsupported, "unsupported target"))
            }
        };
        if !self.is_async() {
            return MaybeAsync::ready(work(self, ctx, path));
        }
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        self.spawn_meta(move |this| work(this, &ctx, path.as_ref()))
    }
}

#[cfg(feature = "graph")]
mod graph_binding {
    use super::*;
    use anymount_graph::{
        BuildCtx, GraphError, GraphRegistry, NodeFactory, NodeWiring, deserialize_params,
        scope_tag_for,
    };
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LocalParams {
        path: PathBuf,
        #[serde(default)]
        writable: bool,
        #[serde(default)]
        block_symlinks: bool,
    }

    #[derive(Debug)]
    struct LocalFactory;

    impl NodeFactory for LocalFactory {
        fn kind(&self) -> &str {
            "local"
        }

        fn inspect(
            &self,
            node_id: &str,
            params: &anymount_graph::toml::Table,
        ) -> Result<NodeWiring, GraphError> {
            let _: LocalParams = deserialize_params(node_id, params)?;
            Ok(NodeWiring::none())
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &anymount_graph::toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: LocalParams = deserialize_params(ctx.node_id, params)?;
            let cfg = LocalConfig {
                root: p.path,
                scope_tag: scope_tag_for(ctx.node_id),
                writable: p.writable,
                block_symlinks: p.block_symlinks,
            };

            #[cfg(windows)]
            let iocp = if ctx.exec_model == SinkExecModel::AsyncEventLoop {
                let reactor = ctx
                    .registry
                    .get_or_try_init_arc("anymount:local:iocp", IocpReactor::new)
                    .map_err(|e| GraphError::RuntimeInit {
                        node: ctx.node_id.to_string(),
                        detail: e.to_string(),
                    })?;
                Some(reactor)
            } else {
                None
            };

            let src = LocalSource::bind(
                cfg,
                ctx.exec_model,
                #[cfg(windows)]
                iocp,
            )
            .map_err(|e| GraphError::RuntimeInit {
                node: ctx.node_id.to_string(),
                detail: e.to_string(),
            })?;
            Ok(Arc::new(src))
        }
    }

    /// Register the `"local"` source node factory into `registry`.
    pub fn register(registry: &mut GraphRegistry) {
        registry.register_node(LocalFactory);
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;
