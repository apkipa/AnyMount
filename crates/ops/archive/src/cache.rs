//! Bounded pure-memory TOC and decoded-entry `moka` cache pools plus deterministic cache-key helpers.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anymount_core::{BlobFingerprint, Bytes, NodeKey};
use moka::sync::Cache;
use path_charset::CharsetPolicy;

#[cfg(feature = "flate")]
use crate::flate::DeflateSeekIndex;
use crate::format::ArchiveToc;
use crate::{DEFAULT_DECODE_BUDGET, DEFAULT_TOC_BUDGET, MAX_SOLID_PREFETCH_BYTES};

/// Key for decoded solid/compressed archive entries inside [`DecodedEntryCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DecodedEntryKey {
    pub fingerprint: BlobFingerprint,
    pub entry_index: usize,
}

/// Key for a shared sparse DEFLATE/Zlib seek checkpoint table inside [`DecodedEntryCache`].
#[cfg(feature = "flate")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SeekIndexKey {
    pub fingerprint: BlobFingerprint,
    pub stream_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CacheItemKey {
    Entry(DecodedEntryKey),
    #[cfg(feature = "flate")]
    SeekIndex(SeekIndexKey),
}

#[derive(Clone)]
enum CacheItemValue {
    Entry(Bytes),
    #[cfg(feature = "flate")]
    SeekIndex(Arc<DeflateSeekIndex>),
}

impl CacheItemValue {
    fn weight_bytes(&self) -> u32 {
        let len = match self {
            Self::Entry(data) => data.len(),
            #[cfg(feature = "flate")]
            Self::SeekIndex(idx) => idx.approx_bytes(),
        };
        len.max(1).min(u32::MAX as usize) as u32
    }
}

/// Shared byte-weighted `moka` cache for decoded entries (7z/RAR solid traversal) and shared
/// DEFLATE/Zlib sparse seek checkpoint tables, all accounted under one `decode_budget`.
pub struct DecodedEntryCache {
    budget_bytes: usize,
    cache: Cache<CacheItemKey, CacheItemValue>,
    stream_opens: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    seek_hits: AtomicU64,
}

impl fmt::Debug for DecodedEntryCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedEntryCache")
            .field("budget_bytes", &self.budget_bytes)
            .finish()
    }
}

impl DecodedEntryCache {
    pub fn new(budget_bytes: usize) -> Arc<Self> {
        let cache = Cache::builder()
            .max_capacity(budget_bytes as u64)
            .weigher(|_k: &CacheItemKey, v: &CacheItemValue| v.weight_bytes())
            .build();
        Arc::new(Self {
            budget_bytes,
            cache,
            stream_opens: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            seek_hits: AtomicU64::new(0),
        })
    }

    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    /// Per-read byte budget cap for solid-block opportunistic predecessor capture.
    pub fn solid_prefetch_cap(&self) -> u64 {
        (self.budget_bytes / 2).min(MAX_SOLID_PREFETCH_BYTES) as u64
    }

    pub fn get(&self, key: DecodedEntryKey) -> Option<Bytes> {
        if self.budget_bytes == 0 {
            return None;
        }
        match self.cache.get(&CacheItemKey::Entry(key)) {
            Some(CacheItemValue::Entry(hit)) => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                Some(hit)
            }
            _ => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Opportunistically checks the cache without incrementing `misses` (for secondary checks
    /// inside `SolidStreamPool` after the caller already recorded the primary miss).
    pub(crate) fn peek(&self, key: DecodedEntryKey) -> Option<Bytes> {
        if self.budget_bytes == 0 {
            return None;
        }
        match self.cache.get(&CacheItemKey::Entry(key)) {
            Some(CacheItemValue::Entry(hit)) => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                Some(hit)
            }
            _ => None,
        }
    }

    pub fn contains(&self, key: DecodedEntryKey) -> bool {
        self.budget_bytes > 0 && self.cache.contains_key(&CacheItemKey::Entry(key))
    }

    pub fn insert(&self, key: DecodedEntryKey, data: Bytes) {
        if self.budget_bytes == 0 || data.len() > self.budget_bytes {
            return;
        }
        self.cache
            .insert(CacheItemKey::Entry(key), CacheItemValue::Entry(data));
    }

    /// Atomically retrieves or creates a shared [`DeflateSeekIndex`] for `(fingerprint, stream_id)`
    /// budgeted inside this pool's `decode_budget`. Returns `None` when `budget_bytes == 0` or the
    /// uncompressed stream is below the indexing threshold.
    #[cfg(feature = "flate")]
    pub fn get_or_create_seek_index(
        self: &Arc<Self>,
        key: SeekIndexKey,
        uncompressed_size: u64,
    ) -> Option<Arc<DeflateSeekIndex>> {
        let (stride, max_checkpoints) =
            DeflateSeekIndex::plan_geometry(uncompressed_size, self.budget_bytes)?;
        let weak_self = Arc::downgrade(self);
        let item = self.cache.get_with(CacheItemKey::SeekIndex(key), || {
            CacheItemValue::SeekIndex(Arc::new(DeflateSeekIndex::new_attached(
                stride,
                max_checkpoints,
                weak_self,
                key,
            )))
        });
        match item {
            CacheItemValue::SeekIndex(idx) => Some(idx),
            CacheItemValue::Entry(_) => unreachable!("SeekIndex key always stores SeekIndex value"),
        }
    }

    /// Re-weighs `index` in `moka` after new checkpoints are recorded, without resurrecting an
    /// evicted index or clobbering a newer live index under the same key.
    /// Must never be called while holding `index`'s internal mutex.
    #[cfg(feature = "flate")]
    pub(crate) fn refresh_seek_index_weight(
        &self,
        key: SeekIndexKey,
        index: Arc<DeflateSeekIndex>,
    ) {
        if self.budget_bytes == 0 {
            return;
        }
        let budget = self.budget_bytes;
        self.cache
            .entry(CacheItemKey::SeekIndex(key))
            .and_compute_with(|maybe_entry| match maybe_entry {
                Some(entry) => match entry.into_value() {
                    CacheItemValue::SeekIndex(cur) if Arc::ptr_eq(&cur, &index) => {
                        if index.approx_bytes() > budget {
                            moka::ops::compute::Op::Remove
                        } else {
                            moka::ops::compute::Op::Put(CacheItemValue::SeekIndex(Arc::clone(
                                &index,
                            )))
                        }
                    }
                    _ => moka::ops::compute::Op::Nop,
                },
                None => moka::ops::compute::Op::Nop,
            });
    }

    pub fn record_seek_hit(&self) {
        self.seek_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn seek_hits(&self) -> u64 {
        self.seek_hits.load(Ordering::Relaxed)
    }

    pub fn entry_count(&self) -> u64 {
        self.cache.run_pending_tasks();
        self.cache.entry_count()
    }

    /// Returns `(entry_count, weighted_bytes)` after a single housekeeping flush.
    pub fn usage(&self) -> (u64, u64) {
        self.cache.run_pending_tasks();
        (self.cache.entry_count(), self.cache.weighted_size())
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    pub fn record_stream_open(&self) {
        self.stream_opens.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stream_opens(&self) -> u64 {
        self.stream_opens.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TocCacheKey {
    pub(crate) fingerprint: BlobFingerprint,
    pub(crate) options_tag: u64,
}

/// Cache key for archive password-pool probing results (both positive hits and negative exhaustion).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PasswordProbeKey {
    pub archive: BlobFingerprint,
    pub pool_hash: u64,
}

/// Outcome of probing a [`crate::PasswordList`] against an encrypted archive.
///
/// `Debug` redacts the matched secret so passwords never appear in logs.
#[derive(Clone)]
pub enum PasswordProbeState {
    Matched(Arc<str>),
    Exhausted,
}

impl fmt::Debug for PasswordProbeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Matched(_) => f.write_str("PasswordProbeState::Matched(<redacted>)"),
            Self::Exhausted => f.write_str("PasswordProbeState::Exhausted"),
        }
    }
}

/// Bounded cache storing winning passwords (avoiding re-probing across reloads/re-opens) and
/// negative exhaustion results (preventing Explorer retries from re-running PBKDF2 loops).
pub struct PasswordProbeCache {
    cache: Cache<PasswordProbeKey, PasswordProbeState>,
}

impl fmt::Debug for PasswordProbeCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PasswordProbeCache")
            .field("entries", &self.cache.entry_count())
            .finish()
    }
}

impl Default for PasswordProbeCache {
    fn default() -> Self {
        Self {
            cache: Cache::builder().max_capacity(4_096).build(),
        }
    }
}

impl PasswordProbeCache {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn get(&self, key: PasswordProbeKey) -> Option<PasswordProbeState> {
        self.cache.get(&key)
    }

    pub fn insert(&self, key: PasswordProbeKey, state: PasswordProbeState) {
        self.cache.insert(key, state);
    }
}

/// Shared pure-memory concurrent TOC + decoded-entry pool backed by `moka::sync::Cache`,
/// shared across all archive formats inside an [`crate::UnpackNode`] and across multi-Sink
/// compilations via `StatefulRegistry`. Zero OS handles are retained.
pub struct ArchivePool {
    toc_budget_bytes: usize,
    tocs: Cache<TocCacheKey, Arc<dyn ArchiveToc>>,
    decoded: Arc<DecodedEntryCache>,
    passwords: Arc<PasswordProbeCache>,
    toc_hits: AtomicU64,
    toc_misses: AtomicU64,
}

impl fmt::Debug for ArchivePool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchivePool")
            .field("toc_budget_bytes", &self.toc_budget_bytes)
            .field("decode_budget_bytes", &self.decoded.budget_bytes())
            .finish()
    }
}

impl ArchivePool {
    pub fn new(toc_budget_bytes: usize, decode_budget_bytes: usize) -> Arc<Self> {
        let tocs = Cache::builder()
            .max_capacity(toc_budget_bytes as u64)
            .weigher(|_k: &TocCacheKey, toc: &Arc<dyn ArchiveToc>| {
                toc.approx_bytes().max(1).min(u32::MAX as usize) as u32
            })
            .build();
        Arc::new(Self {
            toc_budget_bytes,
            tocs,
            decoded: DecodedEntryCache::new(decode_budget_bytes),
            passwords: PasswordProbeCache::new(),
            toc_hits: AtomicU64::new(0),
            toc_misses: AtomicU64::new(0),
        })
    }

    pub fn with_default_budgets() -> Arc<Self> {
        Self::new(DEFAULT_TOC_BUDGET, DEFAULT_DECODE_BUDGET)
    }

    pub fn toc_budget_bytes(&self) -> usize {
        self.toc_budget_bytes
    }

    /// Returns `(toc_entries, toc_weighted_bytes)` after a single housekeeping flush.
    pub fn toc_usage(&self) -> (u64, u64) {
        self.tocs.run_pending_tasks();
        (self.tocs.entry_count(), self.tocs.weighted_size())
    }

    pub fn toc_hits(&self) -> u64 {
        self.toc_hits.load(Ordering::Relaxed)
    }

    pub fn toc_misses(&self) -> u64 {
        self.toc_misses.load(Ordering::Relaxed)
    }

    pub fn decoded(&self) -> &Arc<DecodedEntryCache> {
        &self.decoded
    }

    pub fn password_cache(&self) -> &Arc<PasswordProbeCache> {
        &self.passwords
    }

    pub fn decoded_entry_count(&self) -> u64 {
        self.decoded.entry_count()
    }

    pub fn stream_open_count(&self) -> u64 {
        self.decoded.stream_opens()
    }

    pub fn seek_hit_count(&self) -> u64 {
        self.decoded.seek_hits()
    }

    pub(crate) fn get_toc(&self, key: TocCacheKey) -> Option<Arc<dyn ArchiveToc>> {
        if self.toc_budget_bytes == 0 {
            return None;
        }
        match self.tocs.get(&key) {
            Some(hit) => {
                self.toc_hits.fetch_add(1, Ordering::Relaxed);
                Some(hit)
            }
            None => {
                self.toc_misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    pub(crate) fn insert_toc(&self, key: TocCacheKey, toc: Arc<dyn ArchiveToc>) {
        if self.toc_budget_bytes == 0 || toc.approx_bytes() > self.toc_budget_bytes {
            return;
        }
        self.tocs.insert(key, toc);
    }
}

/// Deterministic non-zero hash tag for an optional archive password (used in TOC cache keys).
pub fn hash_password_tag(password: Option<&str>) -> u64 {
    match password {
        Some(s) if !s.is_empty() => NodeKey::ROOT_SEED.derive_bytes(s.as_bytes()).as_u64(),
        _ => 0,
    }
}

/// Deterministic hash tag for a [`CharsetPolicy`] (used in TOC cache keys).
pub fn hash_encoding_tag(encoding: CharsetPolicy) -> u64 {
    match encoding {
        CharsetPolicy::Auto => 0xAE00_0001,
        CharsetPolicy::Fixed(cp) => NodeKey::ROOT_SEED
            .derive_bytes(cp.canonical_name().as_bytes())
            .as_u64(),
    }
}

/// Zero-allocation suffix check (ASCII case-insensitive when `match_case == false`).
#[inline]
pub fn ends_with_suffix(name: &str, suffix: &str, match_case: bool) -> bool {
    if match_case {
        name.ends_with(suffix)
    } else {
        let nb = name.as_bytes();
        let sb = suffix.as_bytes();
        nb.len() >= sb.len() && nb[nb.len() - sb.len()..].eq_ignore_ascii_case(sb)
    }
}
