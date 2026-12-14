use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::RwLock;

use anymount_core::{
    BasicAttrPatch, BlobMeta, BlobPlan, Capabilities, CaseSemantics, CreateDisposition, DeleteKind,
    FsNode, IoCtx, LogicalRange, MaybeAsync, Mutability, MutableBlobHandle, NodeKey, NodeKind,
    NodeMeta, ReadIntoOut, SyncBlobLeaf, Timestamp, Timestamps, VfsError, VfsErrorKind, VfsPathRef,
    VfsResult, VolumeSpace, WriteOffset,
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
}

impl MemQuota {
    fn new(quota_bytes: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            quota_bytes,
            used_bytes: AtomicU64::new(0),
        })
    }

    #[inline]
    fn used(&self) -> u64 {
        self.used_bytes.load(Ordering::Relaxed)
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
    }
}

impl MemFile {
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
        }
    }
}

impl SyncBlobLeaf for MemFile {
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
}

#[derive(Debug, Clone)]
enum MemEntry {
    File(Arc<MemFile>),
    Dir(Arc<RwLock<MemDir>>),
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
        let root = Arc::new(RwLock::new(MemDir {
            key: NodeKey::ROOT,
            timestamps: Timestamps {
                created: Some(now),
                modified: Some(now),
                accessed: Some(now),
                changed: Some(now),
            },
            readonly_attr: false,
            children: BTreeMap::new(),
        }));
        Arc::new(Self {
            seed,
            next_id: AtomicU64::new(1),
            root,
            quota: MemQuota::new(quota_bytes),
        })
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
                    let d = Arc::new(RwLock::new(MemDir {
                        key,
                        timestamps: Timestamps {
                            created: Some(now),
                            modified: Some(now),
                            accessed: Some(now),
                            changed: Some(now),
                        },
                        readonly_attr: false,
                        children: BTreeMap::new(),
                    }));
                    g.children.insert(Arc::from(seg), MemEntry::Dir(Arc::clone(&d)));
                    d
                }
            };
            cur = next;
        }

        let bytes: Vec<u8> = content.into();
        self.quota.try_reserve(bytes.len() as u64)?;
        let key = self.alloc_key();
        let file = Arc::new(MemFile {
            key,
            data: RwLock::new(MemFileData {
                bytes,
                timestamps: Timestamps {
                    created: Some(now),
                    modified: Some(now),
                    accessed: Some(now),
                    changed: Some(now),
                },
                readonly_attr: false,
            }),
            quota: Arc::clone(&self.quota),
        });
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

impl MutableBlobHandle for MemFileHandle {
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        let n = self.file.read_at(ctx, offset, dst)?;
        Ok(ReadIntoOut::Filled(n))
    }

    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>> {
        let mut buf = vec![0u8; len];
        match self.file.read_at(ctx, offset, &mut buf) {
            Ok(n) => {
                buf.truncate(n);
                MaybeAsync::ready(Ok(buf))
            }
            Err(e) => MaybeAsync::ready(Err(e)),
        }
    }

    fn write_slice(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: &[u8],
    ) -> MaybeAsync<VfsResult<usize>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let mut g = self.file.data.write();
        let start = match offset {
            WriteOffset::At(off) => match usize::try_from(off) {
                Ok(v) => v,
                Err(_) => {
                    return MaybeAsync::ready(Err(VfsError::new(
                        VfsErrorKind::OutOfSpace,
                        "write offset exceeds addressable memory",
                    )));
                }
            },
            WriteOffset::Append => g.bytes.len(),
        };
        let Some(end) = start.checked_add(data.len()) else {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::OutOfSpace,
                "write length overflow",
            )));
        };
        if g.bytes.len() < end {
            let growth = (end - g.bytes.len()) as u64;
            if let Err(e) = self.file.quota.try_reserve(growth) {
                return MaybeAsync::ready(Err(e));
            }
            g.bytes.resize(end, 0);
        }
        g.bytes[start..end].copy_from_slice(data);
        let now = Timestamp::now();
        g.timestamps.modified = Some(now);
        g.timestamps.changed = Some(now);
        MaybeAsync::ready(Ok(data.len()))
    }

    fn write_owned(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: Vec<u8>,
    ) -> MaybeAsync<VfsResult<usize>> {
        self.write_slice(ctx, offset, &data)
    }

    fn set_len(&self, ctx: &IoCtx, new_len: u64) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let Ok(len) = usize::try_from(new_len) else {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::OutOfSpace,
                "set_len exceeds addressable memory",
            )));
        };
        let mut g = self.file.data.write();
        let old = g.bytes.len();
        if len > old {
            if let Err(e) = self.file.quota.try_reserve((len - old) as u64) {
                return MaybeAsync::ready(Err(e));
            }
            g.bytes.resize(len, 0);
        } else if len < old {
            g.bytes.truncate(len);
            self.file.quota.release((old - len) as u64);
        }
        let now = Timestamp::now();
        g.timestamps.modified = Some(now);
        g.timestamps.changed = Some(now);
        MaybeAsync::ready(Ok(()))
    }

    fn flush(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<()>> {
        MaybeAsync::ready(ctx.cancel.check())
    }

    fn current_meta(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<NodeMeta>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        MaybeAsync::ready(Ok(self.file.snapshot_meta(Arc::clone(&self.name))))
    }

    fn set_basic_attrs(&self, ctx: &IoCtx, patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let mut g = self.file.data.write();
        let mut ts = g.timestamps;
        let ro = &mut g.readonly_attr;
        apply_attr_patch(&mut ts, ro, patch);
        g.timestamps = ts;
        MaybeAsync::ready(Ok(()))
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
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let res = self.state.resolve_entry(path).map(|(name, entry)| match entry {
            MemEntry::File(f) => f.snapshot_meta(name),
            MemEntry::Dir(d) => {
                let g = d.read();
                NodeMeta {
                    key: g.key,
                    canonical_name: name,
                    kind: NodeKind::Tree,
                    timestamps: g.timestamps,
                    readonly_attr: g.readonly_attr,
                }
            }
        });
        MaybeAsync::ready(res)
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let dir = match self.state.resolve_dir(path) {
            Ok(d) => d,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };
        let g = dir.read();
        let cap = limit.unwrap_or(usize::MAX);
        let mut entries = Vec::with_capacity(g.children.len().min(cap));
        for (name, child) in &g.children {
            if entries.len() >= cap {
                break;
            }
            let meta = match child {
                MemEntry::File(f) => f.snapshot_meta(Arc::clone(name)),
                MemEntry::Dir(d) => {
                    let dg = d.read();
                    NodeMeta {
                        key: dg.key,
                        canonical_name: Arc::clone(name),
                        kind: NodeKind::Tree,
                        timestamps: dg.timestamps,
                        readonly_attr: dg.readonly_attr,
                    }
                }
            };
            entries.push(meta);
        }
        MaybeAsync::ready(Ok(entries))
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let res = self.state.resolve_entry(path).and_then(|(name, entry)| match entry {
            MemEntry::File(file) => {
                let meta = file.snapshot_meta(name);
                let plan = BlobPlan::from_sync_leaf(file, LogicalRange::FULL_LIVE);
                Ok((meta, plan))
            }
            MemEntry::Dir(_) => Err(VfsError::new(
                VfsErrorKind::IsADirectory,
                format!("cannot open_read directory: {path}"),
            )),
        });
        MaybeAsync::ready(res)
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
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if path.is_root() {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::IsADirectory,
                "cannot open_mutable root directory",
            )));
        }
        let (parent, name) = match self.state.resolve_parent_dir(path) {
            Ok(v) => v,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };

        let mut pg = parent.write();
        let now = Timestamp::now();
        let file = match pg.children.get(name) {
            Some(MemEntry::Dir(_)) => {
                return MaybeAsync::ready(Err(VfsError::new(
                    VfsErrorKind::IsADirectory,
                    format!("path is a directory: {path}"),
                )));
            }
            Some(MemEntry::File(existing)) => match disposition {
                CreateDisposition::CreateNew => {
                    return MaybeAsync::ready(Err(VfsError::new(
                        VfsErrorKind::AlreadyExists,
                        format!("file already exists: {path}"),
                    )));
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
                    return MaybeAsync::ready(Err(VfsError::not_found(format!(
                        "file not found: {path}"
                    ))));
                }
                CreateDisposition::CreateNew
                | CreateDisposition::OpenOrCreate
                | CreateDisposition::CreateOrTruncate => {
                    let key = self.state.alloc_key();
                    let f = Arc::new(MemFile {
                        key,
                        data: RwLock::new(MemFileData {
                            bytes: Vec::new(),
                            timestamps: Timestamps {
                                created: Some(now),
                                modified: Some(now),
                                accessed: Some(now),
                                changed: Some(now),
                            },
                            readonly_attr: false,
                        }),
                        quota: Arc::clone(&self.state.quota),
                    });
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
        let handle: Box<dyn MutableBlobHandle> = Box::new(MemFileHandle {
            file,
            name: arc_name,
        });
        MaybeAsync::ready(Ok((meta, handle)))
    }

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if path.is_root() {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::AlreadyExists,
                "root directory already exists",
            )));
        }
        let (parent, name) = match self.state.resolve_parent_dir(path) {
            Ok(v) => v,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };
        let mut pg = parent.write();
        if pg.children.contains_key(name) {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::AlreadyExists,
                format!("already exists: {path}"),
            )));
        }
        let now = Timestamp::now();
        let key = self.state.alloc_key();
        let ts = Timestamps {
            created: Some(now),
            modified: Some(now),
            accessed: Some(now),
            changed: Some(now),
        };
        let dir = Arc::new(RwLock::new(MemDir {
            key,
            timestamps: ts,
            readonly_attr: false,
            children: BTreeMap::new(),
        }));
        let arc_name: Arc<str> = Arc::from(name);
        pg.children.insert(Arc::clone(&arc_name), MemEntry::Dir(dir));
        pg.timestamps.modified = Some(now);
        pg.timestamps.changed = Some(now);

        MaybeAsync::ready(Ok(NodeMeta {
            key,
            canonical_name: arc_name,
            kind: NodeKind::Tree,
            timestamps: ts,
            readonly_attr: false,
        }))
    }

    fn check_deletable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if path.is_root() {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::Busy,
                "cannot delete root directory",
            )));
        }
        let res = self.state.resolve_entry(path).and_then(|(_, entry)| match (entry, kind) {
            (MemEntry::File(_), DeleteKind::DirOnly) => {
                Err(VfsError::new(VfsErrorKind::NotADirectory, "not a directory"))
            }
            (MemEntry::Dir(_), DeleteKind::FileOnly) => {
                Err(VfsError::new(VfsErrorKind::IsADirectory, "is a directory"))
            }
            (MemEntry::Dir(d), _) => {
                if !d.read().children.is_empty() {
                    Err(VfsError::new(
                        VfsErrorKind::DirectoryNotEmpty,
                        format!("directory not empty: {path}"),
                    ))
                } else {
                    Ok(())
                }
            }
            (MemEntry::File(_), _) => Ok(()),
        });
        MaybeAsync::ready(res)
    }

    fn delete(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if path.is_root() {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::Busy,
                "cannot delete root directory",
            )));
        }
        let (parent, name) = match self.state.resolve_parent_dir(path) {
            Ok(v) => v,
            Err(e) => {
                let err = if e.kind() == VfsErrorKind::ParentNotFound {
                    VfsError::not_found(format!("path not found: {path}"))
                } else {
                    e
                };
                return MaybeAsync::ready(Err(err));
            }
        };
        let mut pg = parent.write();
        let Some(entry) = pg.children.get(name) else {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("path not found: {path}"))));
        };
        match (entry, kind) {
            (MemEntry::File(_), DeleteKind::DirOnly) => {
                return MaybeAsync::ready(Err(VfsError::new(
                    VfsErrorKind::NotADirectory,
                    "not a directory",
                )));
            }
            (MemEntry::Dir(_), DeleteKind::FileOnly) => {
                return MaybeAsync::ready(Err(VfsError::new(
                    VfsErrorKind::IsADirectory,
                    "is a directory",
                )));
            }
            (MemEntry::Dir(d), _) => {
                if !d.read().children.is_empty() {
                    return MaybeAsync::ready(Err(VfsError::new(
                        VfsErrorKind::DirectoryNotEmpty,
                        format!("directory not empty: {path}"),
                    )));
                }
            }
            (MemEntry::File(_), _) => {}
        }
        pg.children.remove(name);
        let now = Timestamp::now();
        pg.timestamps.modified = Some(now);
        pg.timestamps.changed = Some(now);
        MaybeAsync::ready(Ok(()))
    }

    fn rename(
        &self,
        ctx: &IoCtx,
        from: VfsPathRef<'_>,
        to: VfsPathRef<'_>,
        replace_if_exists: bool,
    ) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if from.is_root() || to.is_root() {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::Busy,
                "cannot rename root directory",
            )));
        }
        if from == to {
            return MaybeAsync::ready(self.state.resolve_entry(from).map(|_| ()));
        }
        if to.strip_prefix(from).is_some() {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::InvalidPath,
                "cannot rename directory into its own descendant",
            )));
        }

        let (from_parent, from_name) = match self.state.resolve_parent_dir(from) {
            Ok(v) => v,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };
        let (to_parent, to_name) = match self.state.resolve_parent_dir(to) {
            Ok(v) => v,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };

        let same_parent = Arc::ptr_eq(&from_parent, &to_parent);
        let now = Timestamp::now();

        if same_parent {
            let mut pg = from_parent.write();
            let Some(src_entry) = pg.children.get(from_name).cloned() else {
                return MaybeAsync::ready(Err(VfsError::not_found(format!("not found: {from}"))));
            };
            if let Err(e) = validate_rename_target(pg.children.get(to_name), &src_entry, replace_if_exists) {
                return MaybeAsync::ready(Err(e));
            }
            pg.children.remove(from_name);
            pg.children.insert(Arc::from(to_name), src_entry);
            pg.timestamps.modified = Some(now);
            pg.timestamps.changed = Some(now);
            return MaybeAsync::ready(Ok(()));
        }

        // Lock two distinct parent directories in canonical pointer address order to guarantee zero AB-BA deadlock.
        let from_addr = Arc::as_ptr(&from_parent) as usize;
        let to_addr = Arc::as_ptr(&to_parent) as usize;
        let (mut fg, mut tg) = if from_addr < to_addr {
            let a = from_parent.write();
            let b = to_parent.write();
            (a, b)
        } else {
            let b = to_parent.write();
            let a = from_parent.write();
            (a, b)
        };

        let Some(src_entry) = fg.children.get(from_name).cloned() else {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("not found: {from}"))));
        };
        if let Err(e) = validate_rename_target(tg.children.get(to_name), &src_entry, replace_if_exists) {
            return MaybeAsync::ready(Err(e));
        }
        fg.children.remove(from_name);
        tg.children.insert(Arc::from(to_name), src_entry);
        fg.timestamps.modified = Some(now);
        fg.timestamps.changed = Some(now);
        tg.timestamps.modified = Some(now);
        tg.timestamps.changed = Some(now);
        MaybeAsync::ready(Ok(()))
    }

    fn set_basic_attrs(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        patch: BasicAttrPatch,
    ) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let res = self.state.resolve_entry(path).map(|(_, entry)| match entry {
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
        });
        MaybeAsync::ready(res)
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
    use anymount_graph::{
        BuildCtx, GraphError, GraphRegistry, NodeFactory, NodeWiring, deserialize_params,
        parse_byte_size, scope_tag_for,
    };
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct MemFsParams {
        #[serde(default)]
        quota: Option<String>,
    }

    #[derive(Debug)]
    struct MemFsFactory;

    impl NodeFactory for MemFsFactory {
        fn kind(&self) -> &str {
            "mem_fs"
        }

        fn inspect(
            &self,
            node_id: &str,
            params: &anymount_graph::toml::Table,
        ) -> Result<NodeWiring, GraphError> {
            let p: MemFsParams = deserialize_params(node_id, params)?;
            if let Some(q) = &p.quota {
                parse_byte_size(q).map_err(|detail| GraphError::InvalidParam {
                    id: node_id.to_string(),
                    detail,
                })?;
            }
            Ok(NodeWiring::none())
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &anymount_graph::toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: MemFsParams = deserialize_params(ctx.node_id, params)?;
            let quota_bytes = match p.quota {
                Some(q) => Some(parse_byte_size(&q).map_err(|detail| GraphError::InvalidParam {
                    id: ctx.node_id.to_string(),
                    detail,
                })?),
                None => None,
            };
            let scope_tag = scope_tag_for(ctx.node_id);
            let state = ctx
                .registry
                .get_or_init_arc(ctx.node_id, || MemFsState::new(scope_tag, quota_bytes));
            Ok(Arc::new(MemFs::from_state(state)))
        }
    }

    /// Register the `"mem_fs"` source node factory into `registry`.
    pub fn register(registry: &mut GraphRegistry) {
        registry.register_node(MemFsFactory);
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
