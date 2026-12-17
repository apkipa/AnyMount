use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anymount_core::{
    BasicAttrPatch, BlobPlan, Bytes, Capabilities, CaseSemantics, CreateDisposition, DeleteKind,
    FsNode, IoCtx, MaybeAsync, MutableBlobHandle, NodeMeta, ReadIntoOut, VfsError, VfsErrorKind,
    VfsPath, VfsPathRef, VfsResult, VolumeSpace, WriteOffset,
};
use moka::Expiry;
use moka::sync::Cache;

pub const DEFAULT_META_CACHE_TTL: Duration = Duration::from_secs(5);
pub const DEFAULT_META_CACHE_MAX_ENTRIES: usize = 16_384;

type CachePathKey = Arc<str>;

fn cache_key(path: VfsPathRef<'_>, fold_case: bool) -> CachePathKey {
    let s = path.as_str();
    if !fold_case || (s.is_ascii() && !s.bytes().any(|b| b.is_ascii_uppercase())) {
        Arc::from(s)
    } else {
        Arc::from(s.to_lowercase())
    }
}

fn key_in_subtree(key: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    key == prefix
        || (key.len() > prefix.len()
            && key.starts_with(prefix)
            && key.as_bytes()[prefix.len()] == b'/')
}

struct LookupExpiry {
    ttl: Duration,
    negative_ttl: Option<Duration>,
}

impl Expiry<CachePathKey, Option<NodeMeta>> for LookupExpiry {
    fn expire_after_create(
        &self,
        _key: &CachePathKey,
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
        _key: &CachePathKey,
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
    lookups: Cache<CachePathKey, Option<NodeMeta>>,
    lists: Cache<CachePathKey, Arc<[NodeMeta]>>,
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

    fn get_lookup(&self, path: VfsPathRef<'_>, fold_case: bool) -> Option<Option<NodeMeta>> {
        let key = cache_key(path, fold_case);
        if let Some(val) = self.lookups.get(&key) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Some(val);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    fn put_lookup(&self, path: VfsPathRef<'_>, meta: Option<NodeMeta>, fold_case: bool) {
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
        self.lookups.insert(cache_key(path, fold_case), meta);
    }

    fn get_list(&self, path: VfsPathRef<'_>, fold_case: bool) -> Option<Arc<[NodeMeta]>> {
        let key = cache_key(path, fold_case);
        if let Some(children) = self.lists.get(&key) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Some(children);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    fn put_list(&self, path: VfsPath, children: &[NodeMeta], fold_case: bool) {
        if self.ttl.is_zero() {
            return;
        }
        self.lists
            .insert(cache_key(path.as_ref(), fold_case), Arc::from(children));
        // Opportunistically warm individual child `lookup` entries from full directory listings!
        for child in children.iter().take(self.max_entries) {
            if let Ok(cp) = path.join_segment(&child.canonical_name) {
                self.lookups
                    .insert(cache_key(cp.as_ref(), fold_case), Some(child.clone()));
            }
        }
    }

    pub fn invalidate_path_and_parent(&self, path: VfsPathRef<'_>, fold_case: bool) {
        let key = cache_key(path, fold_case);
        self.lookups.invalidate(&key);
        self.lists.invalidate(&key);
        if let Some(parent) = path.parent() {
            let pk = cache_key(parent, fold_case);
            self.lists.invalidate(&pk);
            self.lookups.invalidate(&pk);
        }
    }

    pub fn invalidate_subtree_and_parent(&self, path: VfsPathRef<'_>, fold_case: bool) {
        let key = cache_key(path, fold_case);
        let key_for_lists = Arc::clone(&key);
        let _ = self
            .lookups
            .invalidate_entries_if(move |k, _| key_in_subtree(k, &key));
        let _ = self
            .lists
            .invalidate_entries_if(move |k, _| key_in_subtree(k, &key_for_lists));
        if let Some(parent) = path.parent() {
            let pk = cache_key(parent, fold_case);
            self.lists.invalidate(&pk);
            self.lookups.invalidate(&pk);
        }
        self.lookups.run_pending_tasks();
        self.lists.run_pending_tasks();
    }
}

struct MetaInvalidatingHandle {
    inner: Box<dyn MutableBlobHandle>,
    state: Arc<MetaCacheState>,
    path: VfsPath,
    fold_case: bool,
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
        let fold_case = self.fold_case;
        self.inner.write_slice(ctx, offset, data).map(move |res| {
            if res.is_ok() {
                state.invalidate_path_and_parent(path.as_ref(), fold_case);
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
        let fold_case = self.fold_case;
        self.inner.write_owned(ctx, offset, data).map(move |res| {
            if res.is_ok() {
                state.invalidate_path_and_parent(path.as_ref(), fold_case);
            }
            res
        })
    }

    fn set_len(&self, ctx: &IoCtx, new_len: u64) -> MaybeAsync<VfsResult<()>> {
        let state = Arc::clone(&self.state);
        let path = self.path.clone();
        let fold_case = self.fold_case;
        self.inner.set_len(ctx, new_len).map(move |res| {
            if res.is_ok() {
                state.invalidate_path_and_parent(path.as_ref(), fold_case);
            }
            res
        })
    }

    fn flush(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<()>> {
        let state = Arc::clone(&self.state);
        let path = self.path.clone();
        let fold_case = self.fold_case;
        self.inner.flush(ctx).map(move |res| {
            if res.is_ok() {
                state.invalidate_path_and_parent(path.as_ref(), fold_case);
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
        let fold_case = self.fold_case;
        self.inner.set_basic_attrs(ctx, patch).map(move |res| {
            if res.is_ok() {
                state.invalidate_path_and_parent(path.as_ref(), fold_case);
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
    fold_case: bool,
}

impl fmt::Debug for MetaCacheNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetaCacheNode")
            .field("state", &self.state)
            .field("fold_case", &self.fold_case)
            .finish()
    }
}

impl MetaCacheNode {
    pub fn new(upstream: Arc<dyn FsNode>, state: Arc<MetaCacheState>) -> Self {
        let fold_case = upstream.capabilities().case_semantics == CaseSemantics::CaseInsensitive;
        Self {
            upstream,
            state,
            fold_case,
        }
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
        if let Some(hit) = self.state.get_lookup(path, self.fold_case) {
            return match hit {
                Some(meta) => MaybeAsync::ready(Ok(meta)),
                None => MaybeAsync::ready(Err(VfsError::not_found(format!(
                    "cached not found: {path}"
                )))),
            };
        }

        let state = Arc::clone(&self.state);
        let owned = path.to_owned_path();
        let fold_case = self.fold_case;
        self.upstream.lookup(ctx, path).map(move |res| {
            match &res {
                Ok(meta) => state.put_lookup(owned.as_ref(), Some(meta.clone()), fold_case),
                Err(e) if e.kind() == VfsErrorKind::NotFound => {
                    state.put_lookup(owned.as_ref(), None, fold_case)
                }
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
        if let Some(cached) = self.state.get_list(path, self.fold_case) {
            let take = limit.unwrap_or(cached.len()).min(cached.len());
            return MaybeAsync::ready(Ok(cached[..take].to_vec()));
        }

        let state = Arc::clone(&self.state);
        let owned = path.to_owned_path();
        let cacheable = limit.is_none();
        let fold_case = self.fold_case;
        self.upstream.list(ctx, path, limit).map(move |res| {
            if cacheable
                && let Ok(entries) = &res
            {
                state.put_list(owned, entries, fold_case);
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
        let fold_case = self.fold_case;
        self.upstream
            .open_mutable(ctx, path, disposition, read_access)
            .map(move |res| {
                res.map(|(meta, handle)| {
                    state.invalidate_path_and_parent(owned.as_ref(), fold_case);
                    let wrapped: Box<dyn MutableBlobHandle> = Box::new(MetaInvalidatingHandle {
                        inner: handle,
                        state,
                        path: owned,
                        fold_case,
                    });
                    (meta, wrapped)
                })
            })
    }

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        let state = Arc::clone(&self.state);
        let owned = path.to_owned_path();
        let fold_case = self.fold_case;
        self.upstream.create_dir(ctx, path).map(move |res| {
            if res.is_ok() {
                state.invalidate_path_and_parent(owned.as_ref(), fold_case);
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
        let fold_case = self.fold_case;
        self.upstream.delete(ctx, path, kind).map(move |res| {
            if res.is_ok() {
                state.invalidate_subtree_and_parent(owned.as_ref(), fold_case);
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
        let fold_case = self.fold_case;
        self.upstream
            .rename(ctx, from, to, replace_if_exists)
            .map(move |res| {
                if res.is_ok() {
                    state.invalidate_subtree_and_parent(from_owned.as_ref(), fold_case);
                    state.invalidate_subtree_and_parent(to_owned.as_ref(), fold_case);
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
        let fold_case = self.fold_case;
        self.upstream
            .set_basic_attrs(ctx, path, patch)
            .map(move |res| {
                if res.is_ok() {
                    state.invalidate_path_and_parent(owned.as_ref(), fold_case);
                }
                res
            })
    }
}
