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
///
/// TODO(v0.2):
/// 1. Wire OS memory-pressure notifications (Windows `CreateMemoryResourceNotification` /
///    Linux PSI `/proc/pressure/memory`) to proactively evict cold blocks and trigger allocator
///    purge under host memory pressure, while allowing read-only FUSE3 mounts to opt into kernel
///    Page Cache (`FOPEN_KEEP_CACHE`) to avoid double caching.
/// 2. `moka::sync::Cache` runs eviction lazily on periodic maintenance; pure-miss sequential scans
///    can transiently overshoot `budget_bytes` until read hits or `run_pending_tasks()` trigger
///    housekeeping. Evaluate periodic budgeted housekeeping if strict hard-cap RSS is required.
pub struct BlockCachePool {
    budget_bytes: usize,
    block_size: usize,
    cache: Cache<BlockKey, Arc<Vec<u8>>>,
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
            .weigher(|_key: &BlockKey, value: &Arc<Vec<u8>>| value.len().min(u32::MAX as usize) as u32)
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

    fn get(&self, key: BlockKey) -> Option<Arc<Vec<u8>>> {
        let hit = self.cache.get(&key)?;
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(hit)
    }

    fn record_miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Moves `data` into `Arc<Vec<u8>>` without copying the payload buffer (shrinking only
    /// significantly oversized short tail blocks) and inserts it when within budget.
    fn insert_owned(&self, key: BlockKey, mut data: Vec<u8>) -> Arc<Vec<u8>> {
        if data.capacity() > data.len().saturating_add(4096) {
            data.shrink_to_fit();
        }
        let arc_block = Arc::new(data);
        if self.budget_bytes > 0 && arc_block.len() <= self.budget_bytes {
            self.cache.insert(key, Arc::clone(&arc_block));
        }
        arc_block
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

struct BlockMiss {
    key: BlockKey,
    blk_off: u64,
    in_blk: usize,
    want: usize,
}

struct BlockReadCursor {
    out: Vec<u8>,
    cur_off: u64,
    remaining: usize,
    block_size: usize,
}

impl BlockReadCursor {
    fn new(offset: u64, len: usize, block_size: usize) -> Self {
        Self {
            out: Vec::with_capacity(len),
            cur_off: offset,
            remaining: len,
            block_size,
        }
    }

    fn consume_block(&mut self, block: &[u8], in_blk: usize, want: usize) -> bool {
        if in_blk >= block.len() {
            return false;
        }
        let take = want.min(block.len() - in_blk);
        self.out.extend_from_slice(&block[in_blk..in_blk + take]);
        self.cur_off += take as u64;
        self.remaining -= take;
        block.len() >= self.block_size
    }

    /// Serves consecutive cache hits inline; returns `Ok(None)` when done/EOF or
    /// `Ok(Some(miss))` on the next uncached block.
    fn advance_cached(
        &mut self,
        ctx: &IoCtx,
        pool: &BlockCachePool,
        fp: BlobFingerprint,
    ) -> VfsResult<Option<BlockMiss>> {
        let bs = self.block_size as u64;
        while self.remaining > 0 {
            ctx.cancel.check()?;
            let blk_idx = self.cur_off / bs;
            let in_blk = (self.cur_off % bs) as usize;
            let want = self.remaining.min(self.block_size - in_blk);
            let key = (fp, blk_idx);
            if let Some(block) = pool.get(key) {
                if !self.consume_block(&block, in_blk, want) {
                    return Ok(None);
                }
                continue;
            }
            pool.record_miss();
            return Ok(Some(BlockMiss {
                key,
                blk_off: blk_idx * bs,
                in_blk,
                want,
            }));
        }
        Ok(None)
    }

    fn apply_fetched(&mut self, pool: &BlockCachePool, miss: BlockMiss, fetched: Vec<u8>) -> bool {
        let arc_block = pool.insert_owned(miss.key, fetched);
        self.consume_block(&arc_block, miss.in_blk, miss.want)
    }
}

impl CachedBlobLeaf {
    fn resume_async(
        &self,
        ctx: &IoCtx,
        mut cursor: BlockReadCursor,
        miss: BlockMiss,
        first_fut: anymount_core::BoxFuture<'static, VfsResult<Vec<u8>>>,
    ) -> anymount_core::BoxFuture<'static, VfsResult<Vec<u8>>> {
        let pool = Arc::clone(&self.pool);
        let fp = self.fp;
        let upstream = self.upstream.clone();
        let block_size = self.block_size;
        let ctx = ctx.clone();
        Box::pin(async move {
            let first = first_fut.await?;
            if !cursor.apply_fetched(&pool, miss, first) {
                return Ok(cursor.out);
            }
            while let Some(next) = cursor.advance_cached(&ctx, &pool, fp)? {
                let fetched =
                    BlobExecutor::read_owned(&upstream, &ctx, next.blk_off, block_size).await?;
                if !cursor.apply_fetched(&pool, next, fetched) {
                    break;
                }
            }
            Ok(cursor.out)
        })
    }
}

impl AsyncBlobLeaf for CachedBlobLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Vec<u8>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 {
            return MaybeAsync::ready(Ok(Vec::new()));
        }

        let mut cursor = BlockReadCursor::new(offset, len, self.block_size);
        loop {
            let miss = match cursor.advance_cached(ctx, &self.pool, self.fp) {
                Ok(Some(miss)) => miss,
                Ok(None) => return MaybeAsync::ready(Ok(cursor.out)),
                Err(e) => return MaybeAsync::ready(Err(e)),
            };
            match BlobExecutor::read_owned(&self.upstream, ctx, miss.blk_off, self.block_size)
                .try_into_ready()
            {
                Ok(Ok(fetched)) => {
                    if !cursor.apply_fetched(&self.pool, miss, fetched) {
                        return MaybeAsync::ready(Ok(cursor.out));
                    }
                }
                Ok(Err(e)) => return MaybeAsync::ready(Err(e)),
                Err(first_fut) => {
                    return MaybeAsync::from_boxed(self.resume_async(ctx, cursor, miss, first_fut));
                }
            }
        }
    }

    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        ctx.cancel.check()?;
        if dst.is_empty() {
            return Ok(ReadIntoOut::Filled(0));
        }

        let bs = self.block_size as u64;
        let mut written = 0usize;
        let mut cur_off = offset;
        let mut remaining = dst.len();

        while remaining > 0 {
            ctx.cancel.check()?;
            let blk_idx = cur_off / bs;
            let in_blk = (cur_off % bs) as usize;
            let want = remaining.min(self.block_size - in_blk);
            let key = (self.fp, blk_idx);

            let block = if let Some(hit) = self.pool.get(key) {
                hit
            } else {
                self.pool.record_miss();
                let blk_off = blk_idx * bs;
                let mut block_buf = vec![0u8; self.block_size];
                match BlobExecutor::read_into(&self.upstream, ctx, blk_off, &mut block_buf)? {
                    ReadIntoOut::Filled(n) => {
                        block_buf.truncate(n);
                        self.pool.insert_owned(key, block_buf)
                    }
                    ReadIntoOut::Pending(first_fut) => {
                        drop(block_buf);
                        let mut out = Vec::with_capacity(dst.len());
                        out.extend_from_slice(&dst[..written]);
                        let cursor = BlockReadCursor {
                            out,
                            cur_off,
                            remaining,
                            block_size: self.block_size,
                        };
                        let miss = BlockMiss {
                            key,
                            blk_off,
                            in_blk,
                            want,
                        };
                        return Ok(ReadIntoOut::Pending(
                            self.resume_async(ctx, cursor, miss, first_fut),
                        ));
                    }
                }
            };

            if in_blk >= block.len() {
                break;
            }
            let take = want.min(block.len() - in_blk);
            dst[written..written + take].copy_from_slice(&block[in_blk..in_blk + take]);
            written += take;
            cur_off += take as u64;
            remaining -= take;
            if block.len() < self.block_size {
                break;
            }
        }
        Ok(ReadIntoOut::Filled(written))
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
