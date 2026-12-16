use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::RwLock;

use anymount_core::{
    BasicAttrPatch, BlobMeta, BlobPlan, Bytes, Capabilities, CaseSemantics, CreateDisposition,
    DeleteKind, FsNode, IoCtx, LogicalRange, MaybeAsync, Mutability, MutableBlobHandle, NodeKey,
    NodeKind, NodeMeta, ReadIntoOut, SyncBlobReader, Timestamp, Timestamps, VfsError, VfsErrorKind,
    VfsPathRef, VfsResult, VolumeSpace, WriteOffset,
};

const DEFAULT_MEMFS_FREE_BYTES: u64 = 16 * 1024 * 1024 * 1024; // 16 GiB hint for Explorer

fn apply_attr_patch(ts: &mut Timestamps, readonly_attr: &mut bool, patch: BasicAttrPatch) {
    let now = Timestamp::now();
    if let Some(t) = patch.created {
        ts.created = Some(t);
    }
    if let Some(t) = patch.modified {
        ts.modified = Some(t);
    }
    if let Some(t) = patch.accessed {
        ts.accessed = Some(t);
    }
    if let Some(ro) = patch.readonly_attr {
        *readonly_attr = ro;
    }
    ts.changed = Some(now);
}

#[derive(Debug)]
struct MemQuota {
    quota_bytes: Option<u64>,
    used_bytes: AtomicU64,
    files: AtomicU64,
    dirs: AtomicU64,
}

impl MemQuota {
    fn new(quota_bytes: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            quota_bytes,
            used_bytes: AtomicU64::new(0),
            files: AtomicU64::new(0),
            dirs: AtomicU64::new(0),
        })
    }

    #[inline]
    fn used(&self) -> u64 {
        self.used_bytes.load(Ordering::Relaxed)
    }

    #[inline]
    fn inc_file(&self) {
        self.files.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    fn dec_file(&self) {
        self.files.fetch_sub(1, Ordering::Relaxed);
    }

    #[inline]
    fn inc_dir(&self) {
        self.dirs.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    fn dec_dir(&self) {
        self.dirs.fetch_sub(1, Ordering::Relaxed);
    }

    fn try_reserve(&self, delta: u64) -> VfsResult<()> {
        if delta == 0 {
            return Ok(());
        }
        let Some(limit) = self.quota_bytes else {
            self.used_bytes.fetch_add(delta, Ordering::Relaxed);
            return Ok(());
        };
        let mut cur = self.used_bytes.load(Ordering::Relaxed);
        loop {
            let Some(next) = cur.checked_add(delta) else {
                return Err(VfsError::new(
                    VfsErrorKind::OutOfSpace,
                    format!("MemFs quota ({limit} B) exceeded"),
                ));
            };
            if next > limit {
                return Err(VfsError::new(
                    VfsErrorKind::OutOfSpace,
                    format!("MemFs quota ({limit} B) exceeded (used {cur} B + {delta} B)"),
                ));
            }
            match self.used_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => cur = actual,
            }
        }
    }

    #[inline]
    fn release(&self, delta: u64) {
        if delta > 0 {
            self.used_bytes.fetch_sub(delta, Ordering::Relaxed);
        }
    }
}

// TODO(v0.2): Replace single contiguous `Vec<u8>` with `Inline` (small files) + fixed-page
// sparse `Paged` chunk table (like Linux `tmpfs`) to avoid 2x realloc copies, free capacity
// immediately on `truncate`, support zero-alloc sparse holes, and enable two orthogonal opt-in
// memory policies on page-aligned chunks: `no_paging` (requires `quota`; `VirtualLock`/`mlock`)
// and `zeroize` (explicit scrub on truncate/drop for sensitive temporary payloads).
#[derive(Debug)]
struct MemFileData {
    bytes: Vec<u8>,
    timestamps: Timestamps,
    readonly_attr: bool,
}

#[derive(Debug)]
struct MemFile {
    key: NodeKey,
    data: RwLock<MemFileData>,
    quota: Arc<MemQuota>,
}

impl Drop for MemFile {
    fn drop(&mut self) {
        let len = self.data.get_mut().bytes.len() as u64;
        self.quota.release(len);
        self.quota.dec_file();
    }
}

impl MemFile {
    fn new(key: NodeKey, bytes: Vec<u8>, timestamps: Timestamps, quota: Arc<MemQuota>) -> Arc<Self> {
        quota.inc_file();
        Arc::new(Self {
            key,
            data: RwLock::new(MemFileData {
                bytes,
                timestamps,
                readonly_attr: false,
            }),
            quota,
        })
    }

    fn snapshot_meta(&self, name: Arc<str>) -> NodeMeta {
        let g = self.data.read();
        NodeMeta {
            key: self.key,
            canonical_name: name,
            kind: NodeKind::Blob(BlobMeta {
                size: Some(g.bytes.len() as u64),
                transform_hash: 0,
            }),
            timestamps: g.timestamps,
            readonly_attr: g.readonly_attr,
            attrs: None,
        }
    }
}

impl SyncBlobReader for MemFile {
    fn read_at(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
        ctx.cancel.check()?;
        let g = self.data.read();
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        if start >= g.bytes.len() {
            return Ok(0);
        }
        let n = dst.len().min(g.bytes.len() - start);
        dst[..n].copy_from_slice(&g.bytes[start..start + n]);
        Ok(n)
    }
}

#[derive(Debug)]
struct MemDir {
    key: NodeKey,
    timestamps: Timestamps,
    readonly_attr: bool,
    children: BTreeMap<Arc<str>, MemEntry>,
    /// `Some` for non-root subdirectories so dropping a dir decrements `MemQuota::dirs`.
    counted_quota: Option<Arc<MemQuota>>,
}

impl Drop for MemDir {
    fn drop(&mut self) {
        if let Some(ref q) = self.counted_quota {
            q.dec_dir();
        }
    }
}

impl MemDir {
    fn new_root(timestamps: Timestamps) -> Arc<RwLock<Self>> {
        Arc::new(RwLock::new(Self {
            key: NodeKey::ROOT,
            timestamps,
            readonly_attr: false,
            children: BTreeMap::new(),
            counted_quota: None,
        }))
    }

    fn new_child(key: NodeKey, timestamps: Timestamps, quota: Arc<MemQuota>) -> Arc<RwLock<Self>> {
        quota.inc_dir();
        Arc::new(RwLock::new(Self {
            key,
            timestamps,
            readonly_attr: false,
            children: BTreeMap::new(),
            counted_quota: Some(quota),
        }))
    }
}

#[derive(Debug, Clone)]
enum MemEntry {
    File(Arc<MemFile>),
    Dir(Arc<RwLock<MemDir>>),
}

impl MemEntry {
    fn snapshot_meta(&self, name: Arc<str>) -> NodeMeta {
        match self {
            Self::File(f) => f.snapshot_meta(name),
            Self::Dir(d) => {
                let g = d.read();
                NodeMeta {
                    key: g.key,
                    canonical_name: name,
                    kind: NodeKind::Tree,
                    timestamps: g.timestamps,
                    readonly_attr: g.readonly_attr,
                    attrs: None,
                }
            }
        }
    }
}

/// Shared state for `MemFs`, hosted in `StatefulRegistry` across hot reloads and multi-Sink bindings.
#[derive(Debug)]
pub struct MemFsState {
    seed: NodeKey,
    next_id: AtomicU64,
    root: Arc<RwLock<MemDir>>,
    quota: Arc<MemQuota>,
}

impl MemFsState {
    pub fn new(scope_tag: u64, quota_bytes: Option<u64>) -> Arc<Self> {
        let now = Timestamp::now();
        let seed = NodeKey::ROOT_SEED.derive(scope_tag);
        let root = MemDir::new_root(Timestamps {
            created: Some(now),
            modified: Some(now),
            accessed: Some(now),
            changed: Some(now),
        });
        Arc::new(Self {
            seed,
            next_id: AtomicU64::new(1),
            root,
            quota: MemQuota::new(quota_bytes),
        })
    }

    pub fn used_bytes(&self) -> u64 {
        self.quota.used()
    }

    pub fn quota_bytes(&self) -> Option<u64> {
        self.quota.quota_bytes
    }

    pub fn file_count(&self) -> u64 {
        self.quota.files.load(Ordering::Relaxed)
    }

    pub fn dir_count(&self) -> u64 {
        self.quota.dirs.load(Ordering::Relaxed)
    }

    fn alloc_key(&self) -> NodeKey {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.seed.derive(id)
    }

    /// Convenience helper for pre-populating files (creating parent directories automatically).
    pub fn insert_file(&self, path: VfsPathRef<'_>, content: impl Into<Vec<u8>>) -> VfsResult<()> {
        if path.is_root() {
            return Err(VfsError::new(
                VfsErrorKind::IsADirectory,
                "cannot insert file at root",
            ));
        }
        let now = Timestamp::now();
        let parent_path = path.parent().expect("non-root has parent");
        let name = path.file_name().expect("non-root has file_name");

        let mut cur = Arc::clone(&self.root);
        for seg in parent_path.segments() {
            let next = {
                let mut g = cur.write();
                if let Some(existing) = g.children.get(seg) {
                    match existing {
                        MemEntry::Dir(d) => Arc::clone(d),
                        MemEntry::File(_) => {
                            return Err(VfsError::new(
                                VfsErrorKind::NotADirectory,
                                format!("ancestor '{seg}' is a file"),
                            ));
                        }
                    }
                } else {
                    let key = self.alloc_key();
                    let d = MemDir::new_child(
                        key,
                        Timestamps {
                            created: Some(now),
                            modified: Some(now),
                            accessed: Some(now),
                            changed: Some(now),
                        },
                        Arc::clone(&self.quota),
                    );
                    g.children.insert(Arc::from(seg), MemEntry::Dir(Arc::clone(&d)));
                    d
                }
            };
            cur = next;
        }

        let bytes: Vec<u8> = content.into();
        self.quota.try_reserve(bytes.len() as u64)?;
        let key = self.alloc_key();
        let file = MemFile::new(
            key,
            bytes,
            Timestamps {
                created: Some(now),
                modified: Some(now),
                accessed: Some(now),
                changed: Some(now),
            },
            Arc::clone(&self.quota),
        );
        let mut g = cur.write();
        g.children.insert(Arc::from(name), MemEntry::File(file));
        g.timestamps.modified = Some(now);
        g.timestamps.changed = Some(now);
        Ok(())
    }

    fn resolve_dir(&self, path: VfsPathRef<'_>) -> VfsResult<Arc<RwLock<MemDir>>> {
        let mut cur = Arc::clone(&self.root);
        for seg in path.segments() {
            let next = {
                let g = cur.read();
                match g.children.get(seg) {
                    Some(MemEntry::Dir(d)) => Arc::clone(d),
                    Some(MemEntry::File(_)) => {
                        return Err(VfsError::new(
                            VfsErrorKind::NotADirectory,
                            format!("'{seg}' is not a directory"),
                        ));
                    }
                    None => return Err(VfsError::not_found(format!("directory not found: {path}"))),
                }
            };
            cur = next;
        }
        Ok(cur)
    }

    fn resolve_parent_dir<'a>(
        &self,
        path: VfsPathRef<'a>,
    ) -> VfsResult<(Arc<RwLock<MemDir>>, &'a str)> {
        let parent = path
            .parent()
            .ok_or_else(|| VfsError::new(VfsErrorKind::InvalidPath, "root has no parent"))?;
        let name = path
            .file_name()
            .ok_or_else(|| VfsError::new(VfsErrorKind::InvalidPath, "root has no file name"))?;
        let dir = self.resolve_dir(parent).map_err(|e| {
            if e.kind() == VfsErrorKind::NotFound {
                VfsError::new(
                    VfsErrorKind::ParentNotFound,
                    format!("parent directory not found: {parent}"),
                )
            } else {
                e
            }
        })?;
        Ok((dir, name))
    }

    fn resolve_entry(&self, path: VfsPathRef<'_>) -> VfsResult<(Arc<str>, MemEntry)> {
        if path.is_root() {
            return Ok((Arc::from(""), MemEntry::Dir(Arc::clone(&self.root))));
        }
        let (parent, name) = self.resolve_parent_dir(path).map_err(|e| {
            if e.kind() == VfsErrorKind::ParentNotFound {
                VfsError::not_found(format!("path not found: {path}"))
            } else {
                e
            }
        })?;
        let g = parent.read();
        match g.children.get_key_value(name) {
            Some((k, v)) => Ok((Arc::clone(k), v.clone())),
            None => Err(VfsError::not_found(format!("path not found: {path}"))),
        }
    }
}

/// Pure in-memory writable `FsNode` (supports `unlink-while-open` and `LiveToEof`).
#[derive(Debug, Clone)]
pub struct MemFs {
    state: Arc<MemFsState>,
}

impl MemFs {
    pub fn new(scope_tag: u64) -> Self {
        Self {
            state: MemFsState::new(scope_tag, None),
        }
    }

    pub fn from_state(state: Arc<MemFsState>) -> Self {
        Self { state }
    }

    pub fn state(&self) -> &Arc<MemFsState> {
        &self.state
    }
}

struct MemFileHandle {
    file: Arc<MemFile>,
    name: Arc<str>,
}

impl fmt::Debug for MemFileHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemFileHandle")
            .field("key", &self.file.key)
            .finish()
    }
}

#[inline]
fn ready_vfs<T>(ctx: &IoCtx, f: impl FnOnce() -> VfsResult<T>) -> MaybeAsync<VfsResult<T>> {
    MaybeAsync::ready(ctx.cancel.check().and_then(|()| f()))
}

#[inline]
fn timestamps_now(now: Timestamp) -> Timestamps {
    Timestamps {
        created: Some(now),
        modified: Some(now),
        accessed: Some(now),
        changed: Some(now),
    }
}

fn validate_deletable(entry: &MemEntry, kind: DeleteKind, path: VfsPathRef<'_>) -> VfsResult<()> {
    match (entry, kind) {
        (MemEntry::File(_), DeleteKind::DirOnly) => {
            Err(VfsError::new(VfsErrorKind::NotADirectory, "not a directory"))
        }
        (MemEntry::Dir(_), DeleteKind::FileOnly) => {
            Err(VfsError::new(VfsErrorKind::IsADirectory, "is a directory"))
        }
        (MemEntry::Dir(d), _) if !d.read().children.is_empty() => Err(VfsError::new(
            VfsErrorKind::DirectoryNotEmpty,
            format!("directory not empty: {path}"),
        )),
        _ => Ok(()),
    }
}

impl MutableBlobHandle for MemFileHandle {
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        Ok(ReadIntoOut::Filled(self.file.read_at(ctx, offset, dst)?))
    }

    fn read_owned(
        &self,
        ctx: &IoCtx,
        offset: u64,
        len: usize,
    ) -> MaybeAsync<VfsResult<anymount_core::Bytes>> {
        ready_vfs(ctx, || {
            let mut buf = vec![0u8; len];
            let n = self.file.read_at(ctx, offset, &mut buf)?;
            buf.truncate(n);
            Ok(anymount_core::Bytes::from(buf))
        })
    }

    fn write_slice(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: &[u8],
    ) -> MaybeAsync<VfsResult<usize>> {
        ready_vfs(ctx, || {
            let mut g = self.file.data.write();
            let start = match offset {
                WriteOffset::At(off) => usize::try_from(off).map_err(|_| {
                    VfsError::new(
                        VfsErrorKind::OutOfSpace,
                        "write offset exceeds addressable memory",
                    )
                })?,
                WriteOffset::Append => g.bytes.len(),
            };
            let end = start.checked_add(data.len()).ok_or_else(|| {
                VfsError::new(VfsErrorKind::OutOfSpace, "write length overflow")
            })?;
            if g.bytes.len() < end {
                self.file.quota.try_reserve((end - g.bytes.len()) as u64)?;
                g.bytes.resize(end, 0);
            }
            g.bytes[start..end].copy_from_slice(data);
            let now = Timestamp::now();
            g.timestamps.modified = Some(now);
            g.timestamps.changed = Some(now);
            Ok(data.len())
        })
    }

    fn write_owned(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: Bytes,
    ) -> MaybeAsync<VfsResult<usize>> {
        self.write_slice(ctx, offset, &data)
    }

    fn set_len(&self, ctx: &IoCtx, new_len: u64) -> MaybeAsync<VfsResult<()>> {
        ready_vfs(ctx, || {
            let len = usize::try_from(new_len).map_err(|_| {
                VfsError::new(
                    VfsErrorKind::OutOfSpace,
                    "set_len exceeds addressable memory",
                )
            })?;
            let mut g = self.file.data.write();
            let old = g.bytes.len();
            if len > old {
                self.file.quota.try_reserve((len - old) as u64)?;
                g.bytes.resize(len, 0);
            } else if len < old {
                g.bytes.truncate(len);
                self.file.quota.release((old - len) as u64);
            }
            let now = Timestamp::now();
            g.timestamps.modified = Some(now);
            g.timestamps.changed = Some(now);
            Ok(())
        })
    }

    fn flush(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<()>> {
        MaybeAsync::ready(ctx.cancel.check())
    }

    fn current_meta(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<NodeMeta>> {
        ready_vfs(ctx, || Ok(self.file.snapshot_meta(Arc::clone(&self.name))))
    }

    fn set_basic_attrs(&self, ctx: &IoCtx, patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>> {
        ready_vfs(ctx, || {
            let mut g = self.file.data.write();
            let mut ts = g.timestamps;
            apply_attr_patch(&mut ts, &mut g.readonly_attr, patch);
            g.timestamps = ts;
            Ok(())
        })
    }
}

impl FsNode for MemFs {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            mutability: Mutability::Writable,
            case_semantics: CaseSemantics::CaseSensitive,
        }
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        ready_vfs(ctx, || {
            let (name, entry) = self.state.resolve_entry(path)?;
            Ok(entry.snapshot_meta(name))
        })
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        ready_vfs(ctx, || {
            let dir = self.state.resolve_dir(path)?;
            let g = dir.read();
            let cap = limit.unwrap_or(usize::MAX);
            Ok(g.children
                .iter()
                .take(cap)
                .map(|(name, child)| child.snapshot_meta(Arc::clone(name)))
                .collect())
        })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        ready_vfs(ctx, || match self.state.resolve_entry(path)? {
            (name, MemEntry::File(file)) => Ok((
                file.snapshot_meta(name),
                BlobPlan::from_sync_reader(file, LogicalRange::FULL_LIVE),
            )),
            (_, MemEntry::Dir(_)) => Err(VfsError::new(
                VfsErrorKind::IsADirectory,
                format!("cannot open_read directory: {path}"),
            )),
        })
    }

    fn volume_space_hint(&self, _ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        let used = self.state.quota.used();
        let total = self
            .state
            .quota
            .quota_bytes
            .unwrap_or_else(|| DEFAULT_MEMFS_FREE_BYTES.max(used));
        let free = total.saturating_sub(used);
        MaybeAsync::ready(Some(VolumeSpace {
            total_bytes: total,
            free_bytes: free,
            available_bytes: free,
        }))
    }

    fn open_mutable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        disposition: CreateDisposition,
        _read_access: bool,
    ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)>> {
        ready_vfs(ctx, || {
            if path.is_root() {
                return Err(VfsError::new(
                    VfsErrorKind::IsADirectory,
                    "cannot open_mutable root directory",
                ));
            }
            let (parent, name) = self.state.resolve_parent_dir(path)?;
            let mut pg = parent.write();
            let now = Timestamp::now();
            let file = match pg.children.get(name) {
                Some(MemEntry::Dir(_)) => {
                    return Err(VfsError::new(
                        VfsErrorKind::IsADirectory,
                        format!("path is a directory: {path}"),
                    ));
                }
                Some(MemEntry::File(existing)) => match disposition {
                    CreateDisposition::CreateNew => {
                        return Err(VfsError::new(
                            VfsErrorKind::AlreadyExists,
                            format!("file already exists: {path}"),
                        ));
                    }
                    CreateDisposition::TruncateExisting | CreateDisposition::CreateOrTruncate => {
                        let mut fg = existing.data.write();
                        let old = fg.bytes.len() as u64;
                        fg.bytes.clear();
                        existing.quota.release(old);
                        fg.timestamps.modified = Some(now);
                        fg.timestamps.changed = Some(now);
                        Arc::clone(existing)
                    }
                    CreateDisposition::OpenExisting | CreateDisposition::OpenOrCreate => {
                        Arc::clone(existing)
                    }
                },
                None => match disposition {
                    CreateDisposition::OpenExisting | CreateDisposition::TruncateExisting => {
                        return Err(VfsError::not_found(format!("file not found: {path}")));
                    }
                    CreateDisposition::CreateNew
                    | CreateDisposition::OpenOrCreate
                    | CreateDisposition::CreateOrTruncate => {
                        let f = MemFile::new(
                            self.state.alloc_key(),
                            Vec::new(),
                            timestamps_now(now),
                            Arc::clone(&self.state.quota),
                        );
                        pg.children.insert(Arc::from(name), MemEntry::File(Arc::clone(&f)));
                        pg.timestamps.modified = Some(now);
                        pg.timestamps.changed = Some(now);
                        f
                    }
                },
            };
            drop(pg);

            let arc_name: Arc<str> = Arc::from(name);
            let meta = file.snapshot_meta(Arc::clone(&arc_name));
            Ok((meta, Box::new(MemFileHandle { file, name: arc_name }) as Box<dyn MutableBlobHandle>))
        })
    }

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        ready_vfs(ctx, || {
            if path.is_root() {
                return Err(VfsError::new(
                    VfsErrorKind::AlreadyExists,
                    "root directory already exists",
                ));
            }
            let (parent, name) = self.state.resolve_parent_dir(path)?;
            let mut pg = parent.write();
            if pg.children.contains_key(name) {
                return Err(VfsError::new(
                    VfsErrorKind::AlreadyExists,
                    format!("already exists: {path}"),
                ));
            }
            let now = Timestamp::now();
            let key = self.state.alloc_key();
            let ts = timestamps_now(now);
            let dir = MemDir::new_child(key, ts, Arc::clone(&self.state.quota));
            let arc_name: Arc<str> = Arc::from(name);
            pg.children.insert(Arc::clone(&arc_name), MemEntry::Dir(dir));
            pg.timestamps.modified = Some(now);
            pg.timestamps.changed = Some(now);
            Ok(NodeMeta {
                key,
                canonical_name: arc_name,
                kind: NodeKind::Tree,
                timestamps: ts,
                readonly_attr: false,
                attrs: None,
            })
        })
    }

    fn check_deletable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        ready_vfs(ctx, || {
            if path.is_root() {
                return Err(VfsError::new(VfsErrorKind::Busy, "cannot delete root directory"));
            }
            let (_, entry) = self.state.resolve_entry(path)?;
            validate_deletable(&entry, kind, path)
        })
    }

    fn delete(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        ready_vfs(ctx, || {
            if path.is_root() {
                return Err(VfsError::new(VfsErrorKind::Busy, "cannot delete root directory"));
            }
            let (parent, name) = self.state.resolve_parent_dir(path).map_err(|e| {
                if e.kind() == VfsErrorKind::ParentNotFound {
                    VfsError::not_found(format!("path not found: {path}"))
                } else {
                    e
                }
            })?;
            let mut pg = parent.write();
            let entry = pg
                .children
                .get(name)
                .ok_or_else(|| VfsError::not_found(format!("path not found: {path}")))?;
            validate_deletable(entry, kind, path)?;
            pg.children.remove(name);
            let now = Timestamp::now();
            pg.timestamps.modified = Some(now);
            pg.timestamps.changed = Some(now);
            Ok(())
        })
    }

    fn rename(
        &self,
        ctx: &IoCtx,
        from: VfsPathRef<'_>,
        to: VfsPathRef<'_>,
        replace_if_exists: bool,
    ) -> MaybeAsync<VfsResult<()>> {
        ready_vfs(ctx, || {
            if from.is_root() || to.is_root() {
                return Err(VfsError::new(VfsErrorKind::Busy, "cannot rename root directory"));
            }
            if from == to {
                self.state.resolve_entry(from)?;
                return Ok(());
            }
            if to.strip_prefix(from).is_some() {
                return Err(VfsError::new(
                    VfsErrorKind::InvalidPath,
                    "cannot rename directory into its own descendant",
                ));
            }
            let (from_parent, from_name) = self.state.resolve_parent_dir(from)?;
            let (to_parent, to_name) = self.state.resolve_parent_dir(to)?;
            let now = Timestamp::now();

            if Arc::ptr_eq(&from_parent, &to_parent) {
                let mut pg = from_parent.write();
                let src_entry = pg
                    .children
                    .get(from_name)
                    .cloned()
                    .ok_or_else(|| VfsError::not_found(format!("not found: {from}")))?;
                validate_rename_target(pg.children.get(to_name), &src_entry, replace_if_exists)?;
                pg.children.remove(from_name);
                pg.children.insert(Arc::from(to_name), src_entry);
                pg.timestamps.modified = Some(now);
                pg.timestamps.changed = Some(now);
                return Ok(());
            }

            // Lock two distinct parents in canonical pointer address order (zero AB-BA deadlock).
            let (mut fg, mut tg) = if (Arc::as_ptr(&from_parent) as usize)
                < (Arc::as_ptr(&to_parent) as usize)
            {
                (from_parent.write(), to_parent.write())
            } else {
                let b = to_parent.write();
                (from_parent.write(), b)
            };

            let src_entry = fg
                .children
                .get(from_name)
                .cloned()
                .ok_or_else(|| VfsError::not_found(format!("not found: {from}")))?;
            validate_rename_target(tg.children.get(to_name), &src_entry, replace_if_exists)?;
            fg.children.remove(from_name);
            tg.children.insert(Arc::from(to_name), src_entry);
            fg.timestamps.modified = Some(now);
            fg.timestamps.changed = Some(now);
            tg.timestamps.modified = Some(now);
            tg.timestamps.changed = Some(now);
            Ok(())
        })
    }

    fn set_basic_attrs(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        patch: BasicAttrPatch,
    ) -> MaybeAsync<VfsResult<()>> {
        ready_vfs(ctx, || {
            match self.state.resolve_entry(path)?.1 {
                MemEntry::File(f) => {
                    let mut g = f.data.write();
                    let mut ts = g.timestamps;
                    apply_attr_patch(&mut ts, &mut g.readonly_attr, patch);
                    g.timestamps = ts;
                }
                MemEntry::Dir(d) => {
                    let mut g = d.write();
                    let mut ts = g.timestamps;
                    apply_attr_patch(&mut ts, &mut g.readonly_attr, patch);
                    g.timestamps = ts;
                }
            }
            Ok(())
        })
    }
}

fn validate_rename_target(
    existing: Option<&MemEntry>,
    src: &MemEntry,
    replace_if_exists: bool,
) -> VfsResult<()> {
    let Some(dst) = existing else {
        return Ok(());
    };
    if !replace_if_exists {
        return Err(VfsError::new(
            VfsErrorKind::AlreadyExists,
            "rename target already exists",
        ));
    }
    match (src, dst) {
        (MemEntry::File(_), MemEntry::Dir(_)) => Err(VfsError::new(
            VfsErrorKind::IsADirectory,
            "cannot replace directory with file",
        )),
        (MemEntry::Dir(_), MemEntry::File(_)) => Err(VfsError::new(
            VfsErrorKind::NotADirectory,
            "cannot replace file with directory",
        )),
        (MemEntry::Dir(_), MemEntry::Dir(d)) => {
            if !d.read().children.is_empty() {
                Err(VfsError::new(
                    VfsErrorKind::DirectoryNotEmpty,
                    "cannot replace non-empty directory",
                ))
            } else {
                Ok(())
            }
        }
        (MemEntry::File(_), MemEntry::File(_)) => Ok(()),
    }
}

#[cfg(feature = "graph")]
mod graph_binding {
    use super::*;
    use anymount_graph::{GraphError, GraphRegistry, NodeWiring, parse_byte_size, scope_tag_for};
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct MemFsParams {
        #[serde(default)]
        quota: Option<String>,
    }

    impl anymount_graph::NodeMetrics for MemFsState {
        fn snapshot_metrics(&self) -> Vec<anymount_graph::NodeMetric> {
            use anymount_graph::NodeMetric;
            let used = self.used_bytes();
            let mut out = vec![NodeMetric::bytes("used_bytes", "Used", used)];
            if let Some(quota) = self.quota_bytes() {
                out.push(NodeMetric::bytes("quota_bytes", "Quota", quota));
                if quota > 0 {
                    out.push(NodeMetric::percent(
                        "quota_usage",
                        "Usage",
                        (used as f64) * 100.0 / (quota as f64),
                    ));
                }
            }
            out.push(NodeMetric::count("files", "Files", self.file_count()));
            out.push(NodeMetric::count("dirs", "Dirs", self.dir_count()));
            out
        }
    }

    /// Register the `"memfs"` source node factory into `registry`.
    pub fn register(registry: &mut GraphRegistry) {
        use anymount_graph::{NodeCategory, NodeDescriptor, ParamDescriptor, PortModel};

        registry
            .register_parsed_node(
                "memfs",
                |id, p: MemFsParams| {
                    let quota_bytes = p
                        .quota
                        .as_deref()
                        .map(|q| parse_byte_size(q).map_err(|d| GraphError::invalid_param(id, d)))
                        .transpose()?;
                    Ok((NodeWiring::none(), quota_bytes))
                },
                |ctx, quota_bytes| {
                    let scope_tag = scope_tag_for(ctx.node_id);
                    let state = ctx
                        .registry
                        .get_or_init_observable(ctx.node_id, || MemFsState::new(scope_tag, quota_bytes));
                    Ok(Arc::new(MemFs::from_state(state)))
                },
            )
            .describe_node(
                NodeDescriptor::new(
                    "memfs",
                    "Memory FS",
                    NodeCategory::Source,
                    PortModel::None,
                    "In-memory writable virtual filesystem.",
                )
                .params(vec![
                    ParamDescriptor::byte_size("quota", "Quota")
                        .placeholder("64 MiB")
                        .description("Optional memory limit (e.g. 64 MiB, 1 GiB; omit for unlimited)."),
                ]),
            );
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;

#[cfg(test)]
mod tests {
    use super::*;
    use anymount_core::VfsPath;

    #[test]
    fn quota_enforces_out_of_space_and_reclaims_on_shrink_truncate_and_drop() {
        let state = MemFsState::new(7, Some(16));
        let fs = MemFs::from_state(Arc::clone(&state));
        let ctx = IoCtx::default();
        let a = VfsPath::parse_posix("/a.bin").unwrap();
        let b = VfsPath::parse_posix("/b.bin").unwrap();

        state.insert_file(a.as_ref(), vec![1u8; 10]).unwrap();
        let sp = fs.volume_space_hint(&ctx).unwrap_ready().unwrap();
        assert_eq!((sp.total_bytes, sp.free_bytes), (16, 6));

        // Exceeding quota via insert_file fails cleanly without consuming quota.
        let err = state.insert_file(b.as_ref(), vec![2u8; 7]).unwrap_err();
        assert_eq!(err.kind(), VfsErrorKind::OutOfSpace);
        assert_eq!(fs.volume_space_hint(&ctx).unwrap_ready().unwrap().free_bytes, 6);

        // Mutable write within quota succeeds, exceeding quota fails cleanly.
        let (_, hb) = fs
            .open_mutable(&ctx, b.as_ref(), CreateDisposition::CreateNew, true)
            .unwrap_ready()
            .unwrap();
        hb.write_slice(&ctx, WriteOffset::At(0), &[3u8; 6])
            .unwrap_ready()
            .unwrap();
        assert_eq!(fs.volume_space_hint(&ctx).unwrap_ready().unwrap().free_bytes, 0);
        let err = hb
            .write_slice(&ctx, WriteOffset::Append, &[4u8; 1])
            .unwrap_ready()
            .unwrap_err();
        assert_eq!(err.kind(), VfsErrorKind::OutOfSpace);

        // Shrinking via set_len releases bytes back immediately.
        hb.set_len(&ctx, 2).unwrap_ready().unwrap();
        assert_eq!(fs.volume_space_hint(&ctx).unwrap_ready().unwrap().free_bytes, 4);

        // Unlink-while-open holds bytes until the last handle/plan drops.
        fs.delete(&ctx, b.as_ref(), DeleteKind::FileOnly)
            .unwrap_ready()
            .unwrap();
        assert_eq!(fs.volume_space_hint(&ctx).unwrap_ready().unwrap().free_bytes, 4);
        drop(hb);
        assert_eq!(fs.volume_space_hint(&ctx).unwrap_ready().unwrap().free_bytes, 6);

        // Truncating open_mutable releases bytes immediately.
        let (_, ha) = fs
            .open_mutable(&ctx, a.as_ref(), CreateDisposition::TruncateExisting, true)
            .unwrap_ready()
            .unwrap();
        drop(ha);
        assert_eq!(fs.volume_space_hint(&ctx).unwrap_ready().unwrap().free_bytes, 16);
    }
}
