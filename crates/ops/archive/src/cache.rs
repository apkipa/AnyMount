//! Bounded pure-memory TOC and decoded-entry `moka` cache pools plus deterministic cache-key helpers.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anymount_core::{BlobFingerprint, Bytes, NodeKey};
use path_charset::CharsetPolicy;
use moka::sync::Cache;

use crate::format::ArchiveToc;
use crate::{DEFAULT_DECODE_BUDGET, DEFAULT_TOC_BUDGET, MAX_SOLID_PREFETCH_BYTES};

/// Key for decoded solid/compressed archive entries inside [`DecodedEntryCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DecodedEntryKey {
    pub fingerprint: BlobFingerprint,
    pub entry_index: usize,
}

/// Shared byte-weighted `moka` cache for decoded entries (used by solid/compressed formats like
/// 7z and RAR so sequential solid traversal stays $O(N)$).
pub struct DecodedEntryCache {
    budget_bytes: usize,
    cache: Cache<DecodedEntryKey, Bytes>,
    stream_opens: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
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
            .weigher(|_k: &DecodedEntryKey, data: &Bytes| {
                data.len().max(1).min(u32::MAX as usize) as u32
            })
            .build();
        Arc::new(Self {
            budget_bytes,
            cache,
            stream_opens: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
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
        match self.cache.get(&key) {
            Some(hit) => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                Some(hit)
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    pub fn insert(&self, key: DecodedEntryKey, data: Bytes) {
        if self.budget_bytes == 0 || data.len() > self.budget_bytes {
            return;
        }
        self.cache.insert(key, data);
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

/// Shared pure-memory concurrent TOC + decoded-entry pool backed by `moka::sync::Cache`,
/// shared across all archive formats inside an [`crate::UnpackNode`] and across multi-Sink
/// compilations via `StatefulRegistry`. Zero OS handles are retained.
pub struct ArchivePool {
    toc_budget_bytes: usize,
    tocs: Cache<TocCacheKey, Arc<dyn ArchiveToc>>,
    decoded: Arc<DecodedEntryCache>,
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

    pub fn decoded_entry_count(&self) -> u64 {
        self.decoded.entry_count()
    }

    pub fn stream_open_count(&self) -> u64 {
        self.decoded.stream_opens()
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
