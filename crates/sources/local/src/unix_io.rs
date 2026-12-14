#![forbid(unsafe_code)]

use std::ffi::OsStr;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

use anymount_core::{
    AsyncBlobLeaf, BasicAttrPatch, BlobMeta, CreateDisposition, DeleteKind, IoCtx, MaybeAsync,
    MutableBlobHandle, NodeKey, NodeKind, NodeMeta, ReadIntoOut, SyncBlobLeaf, Timestamp,
    Timestamps, VfsError, VfsErrorKind, VfsPathRef, VfsResult, VolumeSpace, WriteOffset,
};
use parking_lot::Mutex;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat, Timespec, Timestamps as RustixTimestamps,
    UTIME_OMIT, fchmod, fstat, fstatvfs, fsync, ftruncate, futimens, mkdirat, openat, renameat,
    statat, unlinkat,
};
#[cfg(target_os = "linux")]
use rustix::fs::{RenameFlags, ResolveFlags, openat2, renameat_with};
use rustix::io::{Errno, pread, pwrite};

const DEFAULT_FILE_MODE: Mode = Mode::from_raw_mode(0o644);
const DEFAULT_DIR_MODE: Mode = Mode::from_raw_mode(0o755);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct UnixFileIdentity {
    pub dev: u64,
    pub ino: u64,
}

impl UnixFileIdentity {
    #[allow(clippy::unnecessary_cast)]
    pub(crate) fn from_stat(st: &Stat) -> Self {
        Self {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
        }
    }
}

pub(crate) fn map_errno(err: Errno, ctx: &str) -> VfsError {
    let kind = match err {
        Errno::NOENT => VfsErrorKind::NotFound,
        Errno::EXIST => VfsErrorKind::AlreadyExists,
        Errno::NOTDIR => VfsErrorKind::NotADirectory,
        Errno::ISDIR => VfsErrorKind::IsADirectory,
        Errno::NOTEMPTY => VfsErrorKind::DirectoryNotEmpty,
        Errno::ACCESS | Errno::PERM | Errno::LOOP | Errno::XDEV => VfsErrorKind::PermissionDenied,
        Errno::ROFS => VfsErrorKind::ReadOnly,
        Errno::NOSPC | Errno::DQUOT => VfsErrorKind::OutOfSpace,
        Errno::NAMETOOLONG => VfsErrorKind::NameTooLong,
        Errno::INVAL | Errno::BADF => VfsErrorKind::InvalidPath,
        Errno::BUSY | Errno::TXTBSY => VfsErrorKind::Busy,
        Errno::OPNOTSUPP | Errno::NOSYS => VfsErrorKind::Unsupported,
        Errno::INTR | Errno::CANCELED => VfsErrorKind::Cancelled,
        Errno::TIMEDOUT => VfsErrorKind::TimedOut,
        _ => VfsErrorKind::Io,
    };
    VfsError::new(kind, format!("{ctx}: {err}"))
}

pub(crate) fn unix_open_root(root: &Path) -> VfsResult<Arc<OwnedFd>> {
    let fd = openat(
        CWD,
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| map_errno(e, &format!("open root {}", root.display())))?;
    Ok(Arc::new(fd))
}

fn rel_str(path: VfsPathRef<'_>) -> &str {
    if path.is_root() { "." } else { path.as_str() }
}

/// Opens `path` relative to `root_fd` in a single syscall:
/// - `block_symlinks = false`: `openat` (follows OS native symlinks).
/// - `block_symlinks = true` (Linux): `openat2(RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH)` rejecting
///   any intermediate or final symlink or escape in one atomic kernel traversal.
pub(crate) fn unix_open_path(
    root_fd: &OwnedFd,
    path: VfsPathRef<'_>,
    oflags: OFlags,
    mode: Mode,
    block_symlinks: bool,
) -> VfsResult<OwnedFd> {
    let rel = rel_str(path);
    let flags = oflags | OFlags::CLOEXEC;

    #[cfg(target_os = "linux")]
    if block_symlinks {
        let resolve = ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH;
        match openat2(root_fd, rel, flags, mode, resolve) {
            Ok(fd) => return Ok(fd),
            Err(Errno::LOOP) | Err(Errno::XDEV) => {
                return Err(VfsError::new(
                    VfsErrorKind::PermissionDenied,
                    format!("symlink or root escape blocked at '{path}'"),
                ));
            }
            Err(Errno::NOSYS) => {
                // Fallback for pre-5.6 Linux kernels without openat2.
                return openat(root_fd, rel, flags | OFlags::NOFOLLOW, mode)
                    .map_err(|e| map_errno(e, &format!("openat(NOFOLLOW) '{path}'")));
            }
            Err(e) => return Err(map_errno(e, &format!("openat2 '{path}'"))),
        }
    }

    #[cfg(not(target_os = "linux"))]
    if block_symlinks {
        return openat(root_fd, rel, flags | OFlags::NOFOLLOW, mode)
            .map_err(|e| map_errno(e, &format!("openat(NOFOLLOW) '{path}'")));
    }

    openat(root_fd, rel, flags, mode).map_err(|e| map_errno(e, &format!("openat '{path}'")))
}

fn open_parent_dir(
    root_fd: &Arc<OwnedFd>,
    path: VfsPathRef<'_>,
    block_symlinks: bool,
) -> VfsResult<(Arc<OwnedFd>, String)> {
    let name = path
        .file_name()
        .ok_or_else(|| VfsError::invalid_path("root path has no parent"))?
        .to_string();
    let parent = path.parent().unwrap_or(VfsPathRef::ROOT);
    if parent.is_root() {
        return Ok((Arc::clone(root_fd), name));
    }
    let fd = unix_open_path(
        root_fd,
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
        block_symlinks,
    )
    .map_err(|e| {
        if e.kind() == VfsErrorKind::NotFound {
            VfsError::new(
                VfsErrorKind::ParentNotFound,
                format!("parent directory not found: {parent}"),
            )
        } else {
            e
        }
    })?;
    Ok((Arc::new(fd), name))
}

#[allow(clippy::unnecessary_cast)]
fn stat_timestamps(st: &Stat) -> Timestamps {
    let to_ts = |secs: i64, nsec: i64| -> Option<Timestamp> {
        let nanos = u32::try_from(nsec.clamp(0, 999_999_999)).ok()?;
        Some(Timestamp::new(secs, nanos))
    };
    let modified = to_ts(st.st_mtime as i64, st.st_mtime_nsec as i64);
    let accessed = to_ts(st.st_atime as i64, st.st_atime_nsec as i64);
    let changed = to_ts(st.st_ctime as i64, st.st_ctime_nsec as i64);
    Timestamps {
        created: modified,
        modified,
        accessed,
        changed,
    }
}

pub(crate) fn stat_to_node_meta(
    st: &Stat,
    name: Arc<str>,
    seed: NodeKey,
    is_root: bool,
) -> (NodeMeta, UnixFileIdentity) {
    let id = UnixFileIdentity::from_stat(st);
    let key = if is_root {
        NodeKey::ROOT
    } else {
        seed.derive_pair(id.dev, id.ino)
    };
    let is_dir = FileType::from_raw_mode(st.st_mode) == FileType::Directory;
    let kind = if is_dir {
        NodeKind::Tree
    } else {
        NodeKind::Blob(BlobMeta {
            size: Some(st.st_size.max(0) as u64),
            transform_hash: 0,
        })
    };
    let readonly_attr = (st.st_mode & 0o222) == 0;
    let meta = NodeMeta {
        key,
        canonical_name: name,
        kind,
        timestamps: stat_timestamps(st),
        readonly_attr,
    };
    (meta, id)
}

pub(crate) fn unix_fstat(fd: &OwnedFd) -> VfsResult<Stat> {
    fstat(fd).map_err(|e| map_errno(e, "fstat"))
}

pub(crate) fn unix_lookup(
    root_fd: &OwnedFd,
    path: VfsPathRef<'_>,
    seed: NodeKey,
    block_symlinks: bool,
) -> VfsResult<NodeMeta> {
    let fd = unix_open_path(root_fd, path, OFlags::RDONLY, Mode::empty(), block_symlinks)?;
    let st = unix_fstat(&fd)?;
    let name: Arc<str> = Arc::from(path.file_name().unwrap_or(""));
    let (meta, _) = stat_to_node_meta(&st, name, seed, path.is_root());
    Ok(meta)
}

pub(crate) fn unix_list_dir(
    root_fd: &OwnedFd,
    path: VfsPathRef<'_>,
    ctx: &IoCtx,
    limit: Option<usize>,
    seed: NodeKey,
    block_symlinks: bool,
) -> VfsResult<Vec<NodeMeta>> {
    let dir_fd = unix_open_path(
        root_fd,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
        block_symlinks,
    )?;
    let mut dir = Dir::read_from(&dir_fd).map_err(|e| map_errno(e, "Dir::read_from"))?;
    let cap = limit.unwrap_or(usize::MAX);
    let mut out = Vec::new();
    let stat_flags = if block_symlinks {
        AtFlags::SYMLINK_NOFOLLOW
    } else {
        AtFlags::empty()
    };

    for entry_res in &mut dir {
        if out.len() >= cap {
            break;
        }
        ctx.cancel.check()?;
        let entry = entry_res.map_err(|e| map_errno(e, "readdir"))?;
        let raw_bytes = entry.file_name().to_bytes();
        if raw_bytes == b"." || raw_bytes == b".." {
            continue;
        }
        let Ok(name_str) = std::str::from_utf8(raw_bytes) else {
            // Skip non-UTF8 OS filenames cleanly rather than aborting the whole directory listing.
            continue;
        };
        let os_name = OsStr::from_bytes(raw_bytes);
        let st = match statat(&dir_fd, os_name, stat_flags) {
            Ok(s) => s,
            Err(_) if !block_symlinks => {
                // Dangling symlink: fallback to lstat so the directory stays listable.
                match statat(&dir_fd, os_name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(s) => s,
                    Err(_) => continue,
                }
            }
            Err(_) => continue,
        };
        let (meta, _) = stat_to_node_meta(&st, Arc::from(name_str), seed, false);
        out.push(meta);
    }

    Ok(out)
}

pub(crate) fn unix_statvfs(root_fd: &OwnedFd) -> Option<VolumeSpace> {
    let vfs = fstatvfs(root_fd).ok()?;
    let unit = if vfs.f_frsize > 0 {
        vfs.f_frsize
    } else {
        vfs.f_bsize
    };
    Some(VolumeSpace {
        total_bytes: vfs.f_blocks.saturating_mul(unit),
        free_bytes: vfs.f_bfree.saturating_mul(unit),
        available_bytes: vfs.f_bavail.saturating_mul(unit),
    })
}

pub(crate) fn unix_create_dir(
    root_fd: &Arc<OwnedFd>,
    path: VfsPathRef<'_>,
    seed: NodeKey,
    block_symlinks: bool,
) -> VfsResult<NodeMeta> {
    let (parent_fd, name) = open_parent_dir(root_fd, path, block_symlinks)?;
    mkdirat(&parent_fd, name.as_str(), DEFAULT_DIR_MODE)
        .map_err(|e| map_errno(e, &format!("mkdirat '{path}'")))?;
    let fd = unix_open_path(
        root_fd,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
        block_symlinks,
    )?;
    let st = unix_fstat(&fd)?;
    let (meta, _) = stat_to_node_meta(&st, Arc::from(name), seed, false);
    Ok(meta)
}

pub(crate) fn unix_check_deletable(
    root_fd: &Arc<OwnedFd>,
    path: VfsPathRef<'_>,
    kind: DeleteKind,
    ctx: &IoCtx,
    block_symlinks: bool,
) -> VfsResult<()> {
    let (parent_fd, name) = open_parent_dir(root_fd, path, block_symlinks)?;
    let st = statat(&parent_fd, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| map_errno(e, &format!("statat '{path}'")))?;
    let is_dir = FileType::from_raw_mode(st.st_mode) == FileType::Directory;
    match (is_dir, kind) {
        (false, DeleteKind::DirOnly) => {
            Err(VfsError::new(VfsErrorKind::NotADirectory, "not a directory"))
        }
        (true, DeleteKind::FileOnly) => {
            Err(VfsError::new(VfsErrorKind::IsADirectory, "is a directory"))
        }
        (true, _) => {
            let dir_fd = openat(
                &parent_fd,
                name.as_str(),
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| map_errno(e, "openat dir"))?;
            let mut dir = Dir::new(dir_fd).map_err(|e| map_errno(e, "Dir::new"))?;
            for entry_res in &mut dir {
                ctx.cancel.check()?;
                let entry = entry_res.map_err(|e| map_errno(e, "readdir"))?;
                let b = entry.file_name().to_bytes();
                if b != b"." && b != b".." {
                    return Err(VfsError::new(
                        VfsErrorKind::DirectoryNotEmpty,
                        "directory not empty",
                    ));
                }
            }
            Ok(())
        }
        (false, _) => Ok(()),
    }
}

pub(crate) fn unix_delete(
    root_fd: &Arc<OwnedFd>,
    path: VfsPathRef<'_>,
    kind: DeleteKind,
    block_symlinks: bool,
) -> VfsResult<()> {
    let (parent_fd, name) = open_parent_dir(root_fd, path, block_symlinks)?;
    let flags = match kind {
        DeleteKind::FileOnly => AtFlags::empty(),
        DeleteKind::DirOnly => AtFlags::REMOVEDIR,
        DeleteKind::Any => {
            let st = statat(&parent_fd, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|e| map_errno(e, &format!("statat '{path}'")))?;
            if FileType::from_raw_mode(st.st_mode) == FileType::Directory {
                AtFlags::REMOVEDIR
            } else {
                AtFlags::empty()
            }
        }
    };
    unlinkat(&parent_fd, name.as_str(), flags)
        .map_err(|e| map_errno(e, &format!("unlinkat '{path}'")))
}

pub(crate) fn unix_rename(
    root_fd: &Arc<OwnedFd>,
    from: VfsPathRef<'_>,
    to: VfsPathRef<'_>,
    replace_if_exists: bool,
    block_symlinks: bool,
) -> VfsResult<()> {
    let (src_parent, src_name) = open_parent_dir(root_fd, from, block_symlinks)?;
    let (dst_parent, dst_name) = open_parent_dir(root_fd, to, block_symlinks)?;

    if !replace_if_exists {
        #[cfg(target_os = "linux")]
        {
            match renameat_with(
                &src_parent,
                src_name.as_str(),
                &dst_parent,
                dst_name.as_str(),
                RenameFlags::NOREPLACE,
            ) {
                Ok(()) => return Ok(()),
                Err(Errno::NOSYS) | Err(Errno::INVAL) => {
                    // Fallback on filesystems without RENAME_NOREPLACE support.
                    if statat(&dst_parent, dst_name.as_str(), AtFlags::SYMLINK_NOFOLLOW).is_ok() {
                        return Err(VfsError::new(
                            VfsErrorKind::AlreadyExists,
                            format!("rename destination already exists: {to}"),
                        ));
                    }
                }
                Err(e) => return Err(map_errno(e, &format!("renameat2 '{from}' -> '{to}'"))),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            if statat(&dst_parent, dst_name.as_str(), AtFlags::SYMLINK_NOFOLLOW).is_ok() {
                return Err(VfsError::new(
                    VfsErrorKind::AlreadyExists,
                    format!("rename destination already exists: {to}"),
                ));
            }
        }
    }

    renameat(&src_parent, src_name.as_str(), &dst_parent, dst_name.as_str())
        .map_err(|e| map_errno(e, &format!("renameat '{from}' -> '{to}'")))
}

fn attr_update_to_timespec(u: Option<Timestamp>) -> Timespec {
    match u {
        None => Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_OMIT,
        },
        Some(ts) => Timespec {
            tv_sec: ts.secs() as _,
            tv_nsec: ts.nanos() as _,
        },
    }
}

pub(crate) fn unix_set_basic_attrs_fd(fd: &OwnedFd, patch: BasicAttrPatch) -> VfsResult<()> {
    if patch.accessed.is_some() || patch.modified.is_some() {
        let times = RustixTimestamps {
            last_access: attr_update_to_timespec(patch.accessed),
            last_modification: attr_update_to_timespec(patch.modified),
        };
        futimens(fd, &times).map_err(|e| map_errno(e, "futimens"))?;
    }
    if let Some(readonly) = patch.readonly_attr {
        let st = unix_fstat(fd)?;
        let perms = st.st_mode & 0o7777;
        let new_perms = if readonly {
            perms & !0o222
        } else {
            perms | 0o200
        };
        if new_perms != perms {
            fchmod(fd, Mode::from_raw_mode(new_perms)).map_err(|e| map_errno(e, "fchmod"))?;
        }
    }
    Ok(())
}

pub(crate) fn unix_set_basic_attrs_path(
    root_fd: &OwnedFd,
    path: VfsPathRef<'_>,
    patch: BasicAttrPatch,
    block_symlinks: bool,
) -> VfsResult<()> {
    let fd = unix_open_path(root_fd, path, OFlags::RDONLY, Mode::empty(), block_symlinks)?;
    unix_set_basic_attrs_fd(&fd, patch)
}

pub(crate) fn unix_open_flags_for_create(
    disposition: CreateDisposition,
    read_access: bool,
) -> OFlags {
    let access = if read_access {
        OFlags::RDWR
    } else {
        OFlags::WRONLY
    };
    let disp = match disposition {
        CreateDisposition::OpenExisting => OFlags::empty(),
        CreateDisposition::CreateNew => OFlags::CREATE | OFlags::EXCL,
        CreateDisposition::OpenOrCreate => OFlags::CREATE,
        CreateDisposition::TruncateExisting => OFlags::TRUNC,
        CreateDisposition::CreateOrTruncate => OFlags::CREATE | OFlags::TRUNC,
    };
    access | disp
}

pub(crate) fn unix_open_mutable_fd(
    root_fd: &OwnedFd,
    path: VfsPathRef<'_>,
    disposition: CreateDisposition,
    read_access: bool,
    block_symlinks: bool,
) -> VfsResult<OwnedFd> {
    let oflags = unix_open_flags_for_create(disposition, read_access);
    unix_open_path(root_fd, path, oflags, DEFAULT_FILE_MODE, block_symlinks)
}

fn pread_all(fd: &OwnedFd, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
    let mut filled = 0usize;
    while filled < dst.len() {
        ctx.cancel.check()?;
        let cur_off = offset.checked_add(filled as u64).ok_or_else(|| {
            VfsError::new(VfsErrorKind::InvalidPath, "pread offset overflow")
        })?;
        match pread(fd, &mut dst[filled..], cur_off) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(Errno::INTR) => continue,
            Err(e) => return Err(map_errno(e, "pread")),
        }
    }
    Ok(filled)
}

fn pwrite_all(
    fd: &OwnedFd,
    append_lock: &Mutex<()>,
    ctx: &IoCtx,
    offset: WriteOffset,
    data: &[u8],
) -> VfsResult<usize> {
    if data.is_empty() {
        ctx.cancel.check()?;
        return Ok(0);
    }
    let _guard = matches!(offset, WriteOffset::Append).then(|| append_lock.lock());
    let base_off = match offset {
        WriteOffset::At(off) => off,
        WriteOffset::Append => unix_fstat(fd)?.st_size.max(0) as u64,
    };
    let mut written = 0usize;
    while written < data.len() {
        ctx.cancel.check()?;
        let cur_off = base_off.checked_add(written as u64).ok_or_else(|| {
            VfsError::new(VfsErrorKind::InvalidPath, "pwrite offset overflow")
        })?;
        match pwrite(fd, &data[written..], cur_off) {
            Ok(0) => {
                return Err(VfsError::new(
                    VfsErrorKind::Io,
                    "pwrite returned 0 bytes written",
                ));
            }
            Ok(n) => written += n,
            Err(Errno::INTR) => continue,
            Err(e) => return Err(map_errno(e, "pwrite")),
        }
    }
    Ok(written)
}

/// Synchronous direct `pread` leaf for `SinkExecModel::SyncThreadPool`.
pub(crate) struct UnixSyncLeaf {
    fd: Arc<OwnedFd>,
}

impl UnixSyncLeaf {
    pub(crate) fn new(fd: OwnedFd) -> Self {
        Self { fd: Arc::new(fd) }
    }

    pub(crate) fn fd(&self) -> &Arc<OwnedFd> {
        &self.fd
    }
}

impl SyncBlobLeaf for UnixSyncLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
        pread_all(&self.fd, ctx, offset, dst)
    }
}

/// Asynchronous `blocking::unblock`-backed `pread` leaf for `SinkExecModel::AsyncEventLoop`
/// (FUSE3 / WebDAV).
pub(crate) struct UnixAsyncLeaf {
    leaf: Arc<UnixSyncLeaf>,
}

impl UnixAsyncLeaf {
    pub(crate) fn new(leaf: Arc<UnixSyncLeaf>) -> Self {
        Self { leaf }
    }
}

impl AsyncBlobLeaf for UnixAsyncLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 {
            return MaybeAsync::ready(Ok(Vec::new()));
        }
        let fd = Arc::clone(self.leaf.fd());
        let ctx = ctx.clone();
        MaybeAsync::pending(blocking::unblock(move || {
            let mut buf = vec![0u8; len];
            let n = pread_all(&fd, &ctx, offset, &mut buf)?;
            buf.truncate(n);
            Ok(buf)
        }))
    }
}

fn query_fd_meta(fd: &OwnedFd, name: Arc<str>, key: NodeKey) -> VfsResult<NodeMeta> {
    let st = unix_fstat(fd)?;
    Ok(NodeMeta {
        key,
        canonical_name: name,
        kind: NodeKind::Blob(BlobMeta {
            size: Some(st.st_size.max(0) as u64),
            transform_hash: 0,
        }),
        timestamps: stat_timestamps(&st),
        readonly_attr: (st.st_mode & 0o222) == 0,
    })
}

/// Unified Unix `MutableBlobHandle` running syscalls directly (`is_async == false`) or offloaded
/// via `blocking::unblock` (`is_async == true`).
pub(crate) struct UnixMutableHandle {
    fd: Arc<OwnedFd>,
    append_lock: Arc<Mutex<()>>,
    is_async: bool,
    name: Arc<str>,
    key: NodeKey,
}

impl UnixMutableHandle {
    pub(crate) fn new(fd: OwnedFd, is_async: bool, name: Arc<str>, key: NodeKey) -> Self {
        Self {
            fd: Arc::new(fd),
            append_lock: Arc::new(Mutex::new(())),
            is_async,
            name,
            key,
        }
    }

    fn run<T, F>(&self, work: F) -> MaybeAsync<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        if self.is_async {
            MaybeAsync::pending(blocking::unblock(work))
        } else {
            MaybeAsync::ready(work())
        }
    }
}

impl MutableBlobHandle for UnixMutableHandle {
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        if !self.is_async {
            let n = pread_all(&self.fd, ctx, offset, dst)?;
            return Ok(ReadIntoOut::Filled(n));
        }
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

    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let fd = Arc::clone(&self.fd);
        let ctx = ctx.clone();
        self.run(move || {
            let mut buf = vec![0u8; len];
            let n = pread_all(&fd, &ctx, offset, &mut buf)?;
            buf.truncate(n);
            Ok(buf)
        })
    }

    fn write_slice(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: &[u8],
    ) -> MaybeAsync<VfsResult<usize>> {
        if !self.is_async {
            return MaybeAsync::ready(pwrite_all(&self.fd, &self.append_lock, ctx, offset, data));
        }
        self.write_owned(ctx, offset, data.to_vec())
    }

    fn write_owned(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: Vec<u8>,
    ) -> MaybeAsync<VfsResult<usize>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let fd = Arc::clone(&self.fd);
        let lock = Arc::clone(&self.append_lock);
        let ctx = ctx.clone();
        self.run(move || pwrite_all(&fd, &lock, &ctx, offset, &data))
    }

    fn set_len(&self, ctx: &IoCtx, new_len: u64) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let fd = Arc::clone(&self.fd);
        self.run(move || ftruncate(&fd, new_len).map_err(|e| map_errno(e, "ftruncate")))
    }

    fn flush(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let fd = Arc::clone(&self.fd);
        self.run(move || fsync(&fd).map_err(|e| map_errno(e, "fsync")))
    }

    fn current_meta(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<NodeMeta>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let fd = Arc::clone(&self.fd);
        let name = Arc::clone(&self.name);
        let key = self.key;
        self.run(move || query_fd_meta(&fd, name, key))
    }

    fn set_basic_attrs(&self, ctx: &IoCtx, patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let fd = Arc::clone(&self.fd);
        self.run(move || unix_set_basic_attrs_fd(&fd, patch))
    }
}
