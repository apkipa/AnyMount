use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anymount_core::{
    BasicAttrPatch, BlobPlan, Bytes, Capabilities, CreateDisposition, DeleteKind, FsNode, IoCtx,
    MaybeAsync, MutableBlobHandle, NodeMeta, ReadIntoOut, VfsError, VfsErrorKind, VfsPath,
    VfsPathRef, VfsResult, VolumeSpace, WriteOffset,
};
use moka::Expiry;
use moka::sync::Cache;

pub const DEFAULT_META_CACHE_TTL: Duration = Duration::from_secs(5);
pub const DEFAULT_META_CACHE_MAX_ENTRIES: usize = 16_384;

struct LookupExpiry {
    ttl: Duration,
    negative_ttl: Option<Duration>,
}

impl Expiry<VfsPath, Option<NodeMeta>> for LookupExpiry {
    fn expire_after_create(
        &self,
        _key: &VfsPath,
        value: &Option<NodeMeta>,
        _created_at: Instant,
    ) -> Option<Duration> {
        match value {
            Some(_) => Some(self.ttl),
            None => Some(self.negative_ttl.unwrap_or(Duration::ZERO)),
        }
    }

    fn expire_after_update(
        &self,
        _key: &VfsPath,
        value: &Option<NodeMeta>,
        _updated_at: Instant,
        _duration_until_expiry: Option<Duration>,
    ) -> Option<Duration> {
        match value {
            Some(_) => Some(self.ttl),
            None => Some(self.negative_ttl.unwrap_or(Duration::ZERO)),
        }
    }
}

/// Shared concurrent TTL metadata cache state (`lookup` + full `list`) backed by `moka::sync::Cache`
/// with per-entry positive/negative `Expiry` and immediate write-through invalidation.
/// Shared across multi-Sink bindings via `StatefulRegistry`.
pub struct MetaCacheState {
    ttl: Duration,
    negative_ttl: Option<Duration>,
    max_entries: usize,
    lookups: Cache<VfsPath, Option<NodeMeta>>,
    lists: Cache<VfsPath, Arc<[NodeMeta]>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl fmt::Debug for MetaCacheState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetaCacheState")
            .field("ttl", &self.ttl)
            .field("negative_ttl", &self.negative_ttl)
            .field("max_entries", &self.max_entries)
            .field("hits", &self.hits())
            .field("misses", &self.misses())
            .finish()
    }
}

impl MetaCacheState {
    pub fn new(ttl: Duration, negative_ttl: Option<Duration>, max_entries: usize) -> Arc<Self> {
        let cap = max_entries.max(64);
        let lookups = Cache::builder()
            .max_capacity(cap as u64)
            .expire_after(LookupExpiry { ttl, negative_ttl })
            .support_invalidation_closures()
            .build();
        let lists = Cache::builder()
            .max_capacity(cap as u64)
            .time_to_live(ttl)
            .support_invalidation_closures()
            .build();
        Arc::new(Self {
            ttl,
            negative_ttl,
            max_entries: cap,
            lookups,
            lists,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        })
    }

    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    pub fn lookup_entry_count(&self) -> u64 {
        self.lookups.run_pending_tasks();
        self.lookups.entry_count()
    }

    pub fn list_entry_count(&self) -> u64 {
        self.lists.run_pending_tasks();
        self.lists.entry_count()
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    fn get_lookup(&self, path: VfsPathRef<'_>) -> Option<Option<NodeMeta>> {
        let owned = path.to_owned_path();
        if let Some(val) = self.lookups.get(&owned) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Some(val);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    fn put_lookup(&self, path: VfsPath, meta: Option<NodeMeta>) {
        let ttl = match meta {
            Some(_) => self.ttl,
            None => match self.negative_ttl {
                Some(nt) if !nt.is_zero() => nt,
                _ => return,
            },
        };
        if ttl.is_zero() {
            return;
        }
        self.lookups.insert(path, meta);
    }

    fn get_list(&self, path: VfsPathRef<'_>) -> Option<Arc<[NodeMeta]>> {
        let owned = path.to_owned_path();
        if let Some(children) = self.lists.get(&owned) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Some(children);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    fn put_list(&self, path: VfsPath, children: &[NodeMeta]) {
        if self.ttl.is_zero() {
            return;
        }
        self.lists.insert(path.clone(), Arc::from(children));
        // Opportunistically warm individual child `lookup` entries from full directory listings!
        for child in children.iter().take(self.max_entries) {
            if let Ok(cp) = path.join_segment(&child.canonical_name) {
                self.lookups.insert(cp, Some(child.clone()));
            }
        }
    }

    pub fn invalidate_path_and_parent(&self, path: VfsPathRef<'_>) {
        let owned = path.to_owned_path();
        self.lookups.invalidate(&owned);
        self.lists.invalidate(&owned);
        if let Some(parent) = path.parent() {
            let po = parent.to_owned_path();
            self.lists.invalidate(&po);
            self.lookups.invalidate(&po);
        }
    }

    pub fn invalidate_subtree_and_parent(&self, path: VfsPathRef<'_>) {
        let owned = path.to_owned_path();
        let owned_for_lists = owned.clone();
        let _ = self
            .lookups
            .invalidate_entries_if(move |k, _| k.as_ref().strip_prefix(owned.as_ref()).is_some());
        let _ = self.lists.invalidate_entries_if(move |k, _| {
            k.as_ref().strip_prefix(owned_for_lists.as_ref()).is_some()
        });
        if let Some(parent) = path.parent() {
            let po = parent.to_owned_path();
            self.lists.invalidate(&po);
            self.lookups.invalidate(&po);
        }
        self.lookups.run_pending_tasks();
        self.lists.run_pending_tasks();
    }
}

struct MetaInvalidatingHandle {
    inner: Box<dyn MutableBlobHandle>,
    state: Arc<MetaCacheState>,
    path: VfsPath,
}

impl MutableBlobHandle for MetaInvalidatingHandle {
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        self.inner.read_into(ctx, offset, dst)
    }

    fn read_owned(
        &self,
        ctx: &IoCtx,
        offset: u64,
        len: usize,
    ) -> MaybeAsync<VfsResult<anymount_core::Bytes>> {
        self.inner.read_owned(ctx, offset, len)
    }

    fn write_slice(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: &[u8],
    ) -> MaybeAsync<VfsResult<usize>> {
        let state = Arc::clone(&self.state);
        let path = self.path.clone();
        self.inner.write_slice(ctx, offset, data).map(move |res| {
            if res.is_ok() {
                state.invalidate_path_and_parent(path.as_ref());
            }
            res
        })
    }

    fn write_owned(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: Bytes,
    ) -> MaybeAsync<VfsResult<usize>> {
        let state = Arc::clone(&self.state);
        let path = self.path.clone();
        self.inner.write_owned(ctx, offset, data).map(move |res| {
            if res.is_ok() {
                state.invalidate_path_and_parent(path.as_ref());
            }
            res
        })
    }

    fn set_len(&self, ctx: &IoCtx, new_len: u64) -> MaybeAsync<VfsResult<()>> {
        let state = Arc::clone(&self.state);
        let path = self.path.clone();
        self.inner.set_len(ctx, new_len).map(move |res| {
            if res.is_ok() {
                state.invalidate_path_and_parent(path.as_ref());
            }
            res
        })
    }

    fn flush(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<()>> {
        let state = Arc::clone(&self.state);
        let path = self.path.clone();
        self.inner.flush(ctx).map(move |res| {
            if res.is_ok() {
                state.invalidate_path_and_parent(path.as_ref());
            }
            res
        })
    }

    fn current_meta(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<NodeMeta>> {
        self.inner.current_meta(ctx)
    }

    fn set_basic_attrs(&self, ctx: &IoCtx, patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>> {
        let state = Arc::clone(&self.state);
        let path = self.path.clone();
        self.inner.set_basic_attrs(ctx, patch).map(move |res| {
            if res.is_ok() {
                state.invalidate_path_and_parent(path.as_ref());
            }
            res
        })
    }
}

/// Explicit graph operator caching `lookup()` and full `list()` metadata with configurable TTL
/// and immediate write-through invalidation.
#[derive(Clone)]
pub struct MetaCacheNode {
    upstream: Arc<dyn FsNode>,
    state: Arc<MetaCacheState>,
}

impl fmt::Debug for MetaCacheNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetaCacheNode")
            .field("state", &self.state)
            .finish()
    }
}

impl MetaCacheNode {
    pub fn new(upstream: Arc<dyn FsNode>, state: Arc<MetaCacheState>) -> Self {
        Self { upstream, state }
    }
}

impl FsNode for MetaCacheNode {
    fn capabilities(&self) -> Capabilities {
        self.upstream.capabilities()
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if let Some(hit) = self.state.get_lookup(path) {
            return match hit {
                Some(meta) => MaybeAsync::ready(Ok(meta)),
                None => MaybeAsync::ready(Err(VfsError::not_found(format!(
                    "cached not found: {path}"
                )))),
            };
        }

        let state = Arc::clone(&self.state);
        let owned = path.to_owned_path();
        self.upstream.lookup(ctx, path).map(move |res| {
            match &res {
                Ok(meta) => state.put_lookup(owned, Some(meta.clone())),
                Err(e) if e.kind() == VfsErrorKind::NotFound => state.put_lookup(owned, None),
                Err(_) => {}
            }
            res
        })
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
        if let Some(cached) = self.state.get_list(path) {
            let take = limit.unwrap_or(cached.len()).min(cached.len());
            return MaybeAsync::ready(Ok(cached[..take].to_vec()));
        }

        let state = Arc::clone(&self.state);
        let owned = path.to_owned_path();
        let cacheable = limit.is_none();
        self.upstream.list(ctx, path, limit).map(move |res| {
            if cacheable
                && let Ok(entries) = &res
            {
                state.put_list(owned, entries);
            }
            res
        })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        self.upstream.open_read(ctx, path)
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
        let state = Arc::clone(&self.state);
        let owned = path.to_owned_path();
        self.upstream
            .open_mutable(ctx, path, disposition, read_access)
            .map(move |res| {
                res.map(|(meta, handle)| {
                    state.invalidate_path_and_parent(owned.as_ref());
                    let wrapped: Box<dyn MutableBlobHandle> = Box::new(MetaInvalidatingHandle {
                        inner: handle,
                        state,
                        path: owned,
                    });
                    (meta, wrapped)
                })
            })
    }

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        let state = Arc::clone(&self.state);
        let owned = path.to_owned_path();
        self.upstream.create_dir(ctx, path).map(move |res| {
            if res.is_ok() {
                state.invalidate_path_and_parent(owned.as_ref());
            }
            res
        })
    }

    fn check_deletable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        self.upstream.check_deletable(ctx, path, kind)
    }

    fn delete(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        let state = Arc::clone(&self.state);
        let owned = path.to_owned_path();
        self.upstream.delete(ctx, path, kind).map(move |res| {
            if res.is_ok() {
                state.invalidate_subtree_and_parent(owned.as_ref());
            }
            res
        })
    }

    fn rename(
        &self,
        ctx: &IoCtx,
        from: VfsPathRef<'_>,
        to: VfsPathRef<'_>,
        replace_if_exists: bool,
    ) -> MaybeAsync<VfsResult<()>> {
        let state = Arc::clone(&self.state);
        let from_owned = from.to_owned_path();
        let to_owned = to.to_owned_path();
        self.upstream
            .rename(ctx, from, to, replace_if_exists)
            .map(move |res| {
                if res.is_ok() {
                    state.invalidate_subtree_and_parent(from_owned.as_ref());
                    state.invalidate_subtree_and_parent(to_owned.as_ref());
                }
                res
            })
    }

    fn set_basic_attrs(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        patch: BasicAttrPatch,
    ) -> MaybeAsync<VfsResult<()>> {
        let state = Arc::clone(&self.state);
        let owned = path.to_owned_path();
        self.upstream
            .set_basic_attrs(ctx, path, patch)
            .map(move |res| {
                if res.is_ok() {
                    state.invalidate_path_and_parent(owned.as_ref());
                }
                res
            })
    }
}
