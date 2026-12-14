use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anymount_core::{
    AsyncBlobLeaf, BasicAttrPatch, BlobExecutor, BlobFingerprint, BlobPlan, Capabilities,
    CreateDisposition, DeleteKind, FsNode, IoCtx, LogicalRange, MaybeAsync, MutableBlobHandle,
    NodeKey, NodeMeta, ReadIntoOut, VfsError, VfsErrorKind, VfsPathRef, VfsResult, VolumeSpace,
    WriteOffset,
};
use moka::sync::Cache;

pub const DEFAULT_BLOCK_SIZE: usize = 256 * 1024;
pub const DEFAULT_BLOCK_CACHE_BUDGET: usize = 64 * 1024 * 1024;
const MIN_BLOCK_SIZE: usize = 4 * 1024;

type BlockKey = (BlobFingerprint, u64);

/// Shared bounded W-TinyLFU concurrent block cache pool backed by `moka::sync::Cache`,
/// keyed by `(BlobFingerprint, block_index)` and weighted by exact block byte size.
/// Zero OS handles are retained; shared across multi-Sink bindings via `StatefulRegistry`.
pub struct BlockCachePool {
    budget_bytes: usize,
    block_size: usize,
    cache: Cache<BlockKey, Arc<[u8]>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl fmt::Debug for BlockCachePool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockCachePool")
            .field("budget_bytes", &self.budget_bytes)
            .field("block_size", &self.block_size)
            .field("hits", &self.hits())
            .field("misses", &self.misses())
            .finish()
    }
}

impl BlockCachePool {
    pub fn try_new(budget_bytes: usize, block_size: usize) -> VfsResult<Arc<Self>> {
        if block_size < MIN_BLOCK_SIZE {
            return Err(VfsError::new(
                VfsErrorKind::InvalidPath,
                format!("block_cache block_size must be >= {MIN_BLOCK_SIZE} bytes"),
            ));
        }
        let cache = Cache::builder()
            .max_capacity(budget_bytes as u64)
            .weigher(|_key: &BlockKey, value: &Arc<[u8]>| value.len().min(u32::MAX as usize) as u32)
            .support_invalidation_closures()
            .build();
        Ok(Arc::new(Self {
            budget_bytes,
            block_size,
            cache,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }))
    }

    pub fn block_size(&self) -> usize {
        self.block_size
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    fn get(&self, key: BlockKey) -> Option<Arc<[u8]>> {
        let hit = self.cache.get(&key)?;
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(hit)
    }

    fn record_miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    fn insert(&self, key: BlockKey, data: Arc<[u8]>) {
        if self.budget_bytes == 0 || data.len() > self.budget_bytes {
            return;
        }
        self.cache.insert(key, data);
    }

    /// Evicts all cached blocks belonging to `node_key` (write-through coherence).
    pub fn invalidate_node(&self, node_key: NodeKey) {
        let _ = self
            .cache
            .invalidate_entries_if(move |k, _| k.0.key == node_key);
        self.cache.run_pending_tasks();
    }

    pub fn clear(&self) {
        self.cache.invalidate_all();
        self.cache.run_pending_tasks();
    }
}

/// `AsyncBlobLeaf` adapter backed by `BlockCachePool`:
/// - Cache HITs return `MaybeAsync::Ready` with zero async boxing (fast in both Dokany and WebDAV).
/// - Cache MISSes against sync upstreams (e.g. `NtSyncLeaf` or `DeflateZipTransform` over `NtSyncLeaf`)
///   also populate the pool and complete synchronously (`MaybeAsync::Ready`).
/// - Cache MISSes against async upstreams (`NtIocpLeaf` / WebDAV) await asynchronously without blocking.
struct CachedBlobLeaf {
    pool: Arc<BlockCachePool>,
    fp: BlobFingerprint,
    upstream: BlobPlan,
    block_size: usize,
}

impl AsyncBlobLeaf for CachedBlobLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 {
            return MaybeAsync::ready(Ok(Vec::new()));
        }

        let bs = self.block_size as u64;
        let mut out = Vec::with_capacity(len);
        let mut cur_off = offset;
        let mut remaining = len;

        while remaining > 0 {
            if let Err(e) = ctx.cancel.check() {
                return MaybeAsync::ready(Err(e));
            }
            let blk_idx = cur_off / bs;
            let in_blk = (cur_off % bs) as usize;
            let want = remaining.min(self.block_size - in_blk);
            let key = (self.fp, blk_idx);

            if let Some(block) = self.pool.get(key) {
                if in_blk >= block.len() {
                    break;
                }
                let take = want.min(block.len() - in_blk);
                out.extend_from_slice(&block[in_blk..in_blk + take]);
                cur_off += take as u64;
                remaining -= take;
                if block.len() < self.block_size {
                    break;
                }
                continue;
            }

            self.pool.record_miss();
            let blk_off = blk_idx * bs;
            match BlobExecutor::read_owned(&self.upstream, ctx, blk_off, self.block_size)
                .try_into_ready()
            {
                Ok(Ok(fetched)) => {
                    let fetched_len = fetched.len();
                    let arc_block: Arc<[u8]> = Arc::from(fetched);
                    self.pool.insert(key, Arc::clone(&arc_block));
                    if in_blk >= fetched_len {
                        break;
                    }
                    let take = want.min(fetched_len - in_blk);
                    out.extend_from_slice(&arc_block[in_blk..in_blk + take]);
                    cur_off += take as u64;
                    remaining -= take;
                    if fetched_len < self.block_size {
                        break;
                    }
                }
                Ok(Err(e)) => return MaybeAsync::ready(Err(e)),
                Err(first_fut) => {
                    let pool = Arc::clone(&self.pool);
                    let fp = self.fp;
                    let upstream = self.upstream.clone();
                    let block_size = self.block_size;
                    let ctx = ctx.clone();
                    return MaybeAsync::pending(async move {
                        let fetched = first_fut.await?;
                        let fetched_len = fetched.len();
                        let arc_block: Arc<[u8]> = Arc::from(fetched);
                        pool.insert(key, Arc::clone(&arc_block));
                        if in_blk < fetched_len {
                            let take = want.min(fetched_len - in_blk);
                            out.extend_from_slice(&arc_block[in_blk..in_blk + take]);
                            cur_off += take as u64;
                            remaining -= take;
                        } else {
                            return Ok(out);
                        }
                        if fetched_len < block_size {
                            return Ok(out);
                        }

                        while remaining > 0 {
                            ctx.cancel.check()?;
                            let blk_idx = cur_off / bs;
                            let in_blk = (cur_off % bs) as usize;
                            let want = remaining.min(block_size - in_blk);
                            let key = (fp, blk_idx);
                            let block = if let Some(hit) = pool.get(key) {
                                hit
                            } else {
                                pool.record_miss();
                                let fetched =
                                    BlobExecutor::read_owned(&upstream, &ctx, blk_idx * bs, block_size)
                                        .await?;
                                let arc_b: Arc<[u8]> = Arc::from(fetched);
                                pool.insert(key, Arc::clone(&arc_b));
                                arc_b
                            };
                            if in_blk >= block.len() {
                                break;
                            }
                            let take = want.min(block.len() - in_blk);
                            out.extend_from_slice(&block[in_blk..in_blk + take]);
                            cur_off += take as u64;
                            remaining -= take;
                            if block.len() < block_size {
                                break;
                            }
                        }
                        Ok(out)
                    });
                }
            }
        }

        MaybeAsync::ready(Ok(out))
    }
}

struct InvalidatingMutableHandle {
    inner: Box<dyn MutableBlobHandle>,
    pool: Arc<BlockCachePool>,
    node_key: NodeKey,
}

impl MutableBlobHandle for InvalidatingMutableHandle {
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        self.inner.read_into(ctx, offset, dst)
    }

    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>> {
        self.inner.read_owned(ctx, offset, len)
    }

    fn write_slice(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: &[u8],
    ) -> MaybeAsync<VfsResult<usize>> {
        let pool = Arc::clone(&self.pool);
        let key = self.node_key;
        self.inner.write_slice(ctx, offset, data).map(move |res| {
            if res.is_ok() {
                pool.invalidate_node(key);
            }
            res
        })
    }

    fn write_owned(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: Vec<u8>,
    ) -> MaybeAsync<VfsResult<usize>> {
        let pool = Arc::clone(&self.pool);
        let key = self.node_key;
        self.inner.write_owned(ctx, offset, data).map(move |res| {
            if res.is_ok() {
                pool.invalidate_node(key);
            }
            res
        })
    }

    fn set_len(&self, ctx: &IoCtx, new_len: u64) -> MaybeAsync<VfsResult<()>> {
        let pool = Arc::clone(&self.pool);
        let key = self.node_key;
        self.inner.set_len(ctx, new_len).map(move |res| {
            if res.is_ok() {
                pool.invalidate_node(key);
            }
            res
        })
    }

    fn flush(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<()>> {
        let pool = Arc::clone(&self.pool);
        let key = self.node_key;
        self.inner.flush(ctx).map(move |res| {
            if res.is_ok() {
                pool.invalidate_node(key);
            }
            res
        })
    }

    fn current_meta(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<NodeMeta>> {
        self.inner.current_meta(ctx)
    }

    fn set_basic_attrs(&self, ctx: &IoCtx, patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>> {
        self.inner.set_basic_attrs(ctx, patch)
    }
}

/// Explicit graph operator caching aligned logical data blocks in a bounded LRU `BlockCachePool`.
/// Particularly effective directly above `unpack` (eliminates repeated DEFLATE re-inflation
/// across 4 KiB OS reads) or slow/encrypted upstream chains.
#[derive(Clone)]
pub struct BlockCacheNode {
    upstream: Arc<dyn FsNode>,
    pool: Arc<BlockCachePool>,
}

impl fmt::Debug for BlockCacheNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockCacheNode")
            .field("pool", &self.pool)
            .finish()
    }
}

impl BlockCacheNode {
    pub fn new(upstream: Arc<dyn FsNode>, pool: Arc<BlockCachePool>) -> Self {
        Self { upstream, pool }
    }
}

impl FsNode for BlockCacheNode {
    fn capabilities(&self) -> Capabilities {
        self.upstream.capabilities()
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        self.upstream.lookup(ctx, path)
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        self.upstream.list(ctx, path, limit)
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        let pool = Arc::clone(&self.pool);
        self.upstream.open_read(ctx, path).map(move |res| {
            res.map(|(meta, plan)| {
                let wrapped = if let Some(fp) = meta.blob_fingerprint() {
                    let block_size = pool.block_size();
                    let leaf = CachedBlobLeaf {
                        pool,
                        fp,
                        upstream: plan,
                        block_size,
                    };
                    BlobPlan::from_async_leaf(Arc::new(leaf), LogicalRange::FULL_LIVE)
                } else {
                    plan
                };
                (meta, wrapped)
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
        let pool = Arc::clone(&self.pool);
        let truncating = matches!(
            disposition,
            CreateDisposition::TruncateExisting | CreateDisposition::CreateOrTruncate
        );
        self.upstream
            .open_mutable(ctx, path, disposition, read_access)
            .map(move |res| {
                res.map(|(meta, handle)| {
                    if truncating {
                        pool.invalidate_node(meta.key);
                    }
                    let wrapped: Box<dyn MutableBlobHandle> = Box::new(InvalidatingMutableHandle {
                        inner: handle,
                        pool,
                        node_key: meta.key,
                    });
                    (meta, wrapped)
                })
            })
    }

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        self.upstream.create_dir(ctx, path)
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
        let pool = Arc::clone(&self.pool);
        self.upstream.delete(ctx, path, kind).map(move |res| {
            if res.is_ok() {
                // Safe conservative clear on delete (avoids stale cached blocks if inode reused).
                pool.clear();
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
        let pool = Arc::clone(&self.pool);
        self.upstream
            .rename(ctx, from, to, replace_if_exists)
            .map(move |res| {
                if res.is_ok() {
                    pool.clear();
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
        self.upstream.set_basic_attrs(ctx, path, patch)
    }
}
