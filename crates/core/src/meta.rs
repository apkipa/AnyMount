use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const WINDOWS_TO_UNIX_EPOCH_SECS: i64 = 11_644_473_600;
const WINDOWS_TICKS_PER_SEC: i64 = 10_000_000;

/// Domain-separated 64-bit stable node key preventing DAG fork / transform ID collisions.
/// Non-root keys always avoid `0` (invalid/no-ID sentinel on Windows/Linux) and `1`
/// (reserved for Linux FUSE `FUSE_ROOT_ID`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeKey(pub u64);

impl NodeKey {
    /// Reserved root key (`1`, matching Linux FUSE `FUSE_ROOT_ID`; FUSE sinks pin the top-level
    /// mount root to `1` even after operator `.derive()` transformations).
    pub const ROOT: Self = Self(1);
    pub const ROOT_SEED: Self = Self(0xA17B_C3D4_E5F6_1357);

    #[inline]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Creates a non-root `NodeKey` from a raw 64-bit value, clamping `0`/`1` away safely.
    #[inline]
    pub const fn from_non_root(raw: u64) -> Self {
        if raw <= 1 {
            Self(raw.wrapping_add(2))
        } else {
            Self(raw)
        }
    }

    /// Deterministic, non-commutative 64-bit avalanche domain derivation.
    /// Guarantees `a.derive(x).derive(y) != a.derive(y).derive(x)` and never returns `0` or `1`.
    #[inline]
    pub fn derive(self, scope_tag: u64) -> Self {
        let mixed = mix64(
            self.0
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .rotate_left(17)
                ^ mix64(scope_tag ^ 0xD1B5_4A32_D192_ED03),
        );
        Self::from_non_root(mixed)
    }

    /// Deterministic domain derivation from a pair of 64-bit OS IDs (e.g. Linux `(st_dev, st_ino)`
    /// or Windows `FILE_ID_128` split into `(lo, hi)`).
    #[inline]
    pub fn derive_pair(self, lo: u64, hi: u64) -> Self {
        self.derive(lo).derive(hi)
    }

    /// Deterministic domain derivation from an arbitrary byte slice (e.g. segment or node id).
    pub fn derive_bytes(self, bytes: &[u8]) -> Self {
        let mut key = self.derive(bytes.len() as u64);
        let (chunks, rem) = bytes.as_chunks::<8>();
        for chunk in chunks {
            let word = u64::from_le_bytes(*chunk);
            key = key.derive(word);
        }
        if !rem.is_empty() {
            let mut tail = [0u8; 8];
            tail[..rem.len()].copy_from_slice(rem);
            key = key.derive(u64::from_le_bytes(tail) ^ ((rem.len() as u64) << 56));
        }
        key
    }
}

#[inline]
pub(crate) fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Compact timestamp (`nanos < 1_000_000_000`) with niche optimization so
/// `size_of::<Option<Timestamp>>() == size_of::<Timestamp>() == 16`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Timestamp {
    secs: i64,
    nanos_plus_one: NonZeroU32,
}

impl Default for Timestamp {
    fn default() -> Self {
        Self::UNIX_EPOCH
    }
}

impl Timestamp {
    pub const UNIX_EPOCH: Self = Self {
        secs: 0,
        nanos_plus_one: NonZeroU32::MIN,
    };

    pub const fn new(secs: i64, nanos: u32) -> Self {
        let clamped = if nanos >= 1_000_000_000 {
            999_999_999
        } else {
            nanos
        };
        Self {
            secs,
            nanos_plus_one: NonZeroU32::new(clamped + 1).expect("clamped + 1 >= 1"),
        }
    }

    pub const fn secs(self) -> i64 {
        self.secs
    }

    pub const fn nanos(self) -> u32 {
        self.nanos_plus_one.get() - 1
    }

    pub fn now() -> Self {
        Self::from_system_time(SystemTime::now())
    }

    pub fn from_system_time(st: SystemTime) -> Self {
        match st.duration_since(UNIX_EPOCH) {
            Ok(d) => Self::new(d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                if d.subsec_nanos() == 0 {
                    Self::new(-(d.as_secs() as i64), 0)
                } else {
                    Self::new(-(d.as_secs() as i64) - 1, 1_000_000_000 - d.subsec_nanos())
                }
            }
        }
    }

    pub fn to_system_time(self) -> SystemTime {
        if self.secs >= 0 {
            UNIX_EPOCH + Duration::new(self.secs as u64, self.nanos())
        } else {
            UNIX_EPOCH
                .checked_sub(Duration::from_secs(self.secs.unsigned_abs()))
                .map(|base| base + Duration::from_nanos(u64::from(self.nanos())))
                .unwrap_or(UNIX_EPOCH)
        }
    }

    /// Converts a Windows FILETIME (100ns ticks since 1601-01-01 UTC) to `Timestamp`.
    /// Returns `None` when `ticks_100ns == 0` (unset) or outside `i64` Unix seconds.
    pub fn from_windows_filetime(ticks_100ns: u64) -> Option<Self> {
        if ticks_100ns == 0 {
            return None;
        }
        const UNIX_EPOCH_100NS: i128 =
            (WINDOWS_TO_UNIX_EPOCH_SECS as i128) * (WINDOWS_TICKS_PER_SEC as i128);
        let rel = (ticks_100ns as i128) - UNIX_EPOCH_100NS;
        let secs = i64::try_from(rel.div_euclid(WINDOWS_TICKS_PER_SEC as i128)).ok()?;
        let rem_ticks = rel.rem_euclid(WINDOWS_TICKS_PER_SEC as i128) as u32;
        Some(Self::new(secs, rem_ticks * 100))
    }

    /// Signed variant for NT `LARGE_INTEGER` FILETIME fields (`<= 0` treated as unset).
    pub fn from_windows_filetime_i64(ticks_100ns: i64) -> Option<Self> {
        if ticks_100ns <= 0 {
            None
        } else {
            Self::from_windows_filetime(ticks_100ns as u64)
        }
    }

    /// Converts to unsigned Windows FILETIME (100ns ticks since 1601-01-01 UTC, clamped >= 0).
    pub fn to_windows_filetime(self) -> u64 {
        let secs = (self.secs as i128) + (WINDOWS_TO_UNIX_EPOCH_SECS as i128);
        let ticks = secs * (WINDOWS_TICKS_PER_SEC as i128) + (self.nanos() / 100) as i128;
        ticks.clamp(0, u64::MAX as i128) as u64
    }

    /// Converts to signed NT `LARGE_INTEGER` FILETIME (clamped to `[0, i64::MAX]`).
    pub fn to_windows_filetime_i64(self) -> i64 {
        self.to_windows_filetime().min(i64::MAX as u64) as i64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Timestamps {
    pub created: Option<Timestamp>,
    pub modified: Option<Timestamp>,
    pub accessed: Option<Timestamp>,
    /// POSIX ctime / NTFS ChangeTime.
    pub changed: Option<Timestamp>,
}

/// Value-type freshness fingerprint computed on demand from `NodeMeta` (single source of truth),
/// invalidating derived indices (TOC / checkpoints / ETag) whenever either upstream blob OR
/// operator transform parameters change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlobFingerprint {
    pub key: NodeKey,
    pub size: Option<u64>,
    pub modified: Option<Timestamp>,
    pub changed: Option<Timestamp>,
    pub transform_hash: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlobMeta {
    /// `None` only when size is unknown/expensive (streaming sources).
    pub size: Option<u64>,
    /// Mixed with operator parameters (e.g. XOR key / `sub_range`) so hot config edits invalidate caches.
    pub transform_hash: u64,
}

impl BlobMeta {
    pub fn with_transform_tag(mut self, tag: u64) -> Self {
        self.transform_hash = mix64(self.transform_hash.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ tag);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeKind {
    Blob(BlobMeta),
    Tree,
}

impl NodeKind {
    pub fn blob_size(&self) -> Option<u64> {
        match self {
            Self::Blob(b) => b.size,
            Self::Tree => None,
        }
    }
}

/// Compact, read-only internal metadata attributes propagated along VFS pipelines
/// (e.g., `cri.subkey`, `video.fps`). Never exposed as OS extended attributes or NTFS ADS.
///
/// Stored as a sorted slice behind an `Arc` so absent attributes cost 8 bytes (zero heap
/// allocations) and archive siblings sharing identical container metadata reuse one `Arc`.
pub type NodeAttrs = Arc<[(Arc<str>, Arc<str>)]>;

/// Constructs a canonical sorted [`NodeAttrs`] from key/value pairs (`None` when empty).
pub fn node_attrs_from_pairs<K, V>(
    pairs: impl IntoIterator<Item = (K, V)>,
) -> Option<NodeAttrs>
where
    K: Into<Arc<str>>,
    V: Into<Arc<str>>,
{
    let mut entries: Vec<(Arc<str>, Arc<str>)> = pairs
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .filter(|(k, _)| !k.is_empty())
        .collect();
    if entries.is_empty() {
        return None;
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.dedup_by(|later, earlier| {
        if later.0 == earlier.0 {
            earlier.1 = Arc::clone(&later.1);
            true
        } else {
            false
        }
    });
    Some(Arc::from(entries))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeMeta {
    pub key: NodeKey,
    /// Lossless original exact case name.
    pub canonical_name: Arc<str>,
    pub kind: NodeKind,
    pub timestamps: Timestamps,
    pub readonly_attr: bool,
    /// Optional internal pipeline attributes propagated between VFS operators.
    pub attrs: Option<NodeAttrs>,
}

impl NodeMeta {
    pub fn is_dir(&self) -> bool {
        matches!(self.kind, NodeKind::Tree)
    }

    pub fn is_blob(&self) -> bool {
        matches!(self.kind, NodeKind::Blob(_))
    }

    pub fn blob_size(&self) -> Option<u64> {
        self.kind.blob_size()
    }

    /// Looks up an internal read-only pipeline attribute by exact key.
    #[inline]
    pub fn attr(&self, key: &str) -> Option<&str> {
        let attrs = self.attrs.as_deref()?;
        attrs
            .binary_search_by(|(k, _)| k.as_ref().cmp(key))
            .ok()
            .map(|idx| attrs[idx].1.as_ref())
    }

    /// Stable 64-bit hash of `self.attrs` (`0` when absent or empty).
    #[inline]
    pub fn attrs_hash(&self) -> u64 {
        let Some(attrs) = self.attrs.as_deref() else {
            return 0;
        };
        if attrs.is_empty() {
            return 0;
        }
        let mut h = NodeKey::ROOT_SEED.derive(0x4E41_5454_5253_3031); // "NATTRS01"
        for (k, v) in attrs {
            h = h.derive_bytes(k.as_bytes()).derive_bytes(b"=").derive_bytes(v.as_bytes());
        }
        h.0.max(1)
    }

    /// Returns a copy with updated `attrs`.
    #[inline]
    pub fn with_attrs(mut self, attrs: Option<NodeAttrs>) -> Self {
        self.attrs = attrs;
        self
    }

    /// Computes a compact `BlobFingerprint` directly from `NodeMeta`'s single source of truth.
    pub fn blob_fingerprint(&self) -> Option<BlobFingerprint> {
        let NodeKind::Blob(blob) = &self.kind else {
            return None;
        };
        Some(BlobFingerprint {
            key: self.key,
            size: blob.size,
            modified: self.timestamps.modified,
            changed: self.timestamps.changed,
            transform_hash: blob.transform_hash,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeSpace {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub available_bytes: u64,
}

impl VolumeSpace {
    /// Preserves `total_bytes` while reporting zero free/available space for read-only views.
    #[inline]
    pub const fn as_read_only(self) -> Self {
        Self {
            total_bytes: self.total_bytes,
            free_bytes: 0,
            available_bytes: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutability {
    ReadOnly,
    Partial,
    Writable,
}

impl Mutability {
    pub fn join(self, other: Self) -> Self {
        if self == other {
            self
        } else {
            Self::Partial
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseSemantics {
    CaseSensitive,
    Mixed,
    CaseInsensitive,
}

impl CaseSemantics {
    pub fn join(self, other: Self) -> Self {
        if self == other {
            self
        } else {
            Self::Mixed
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub mutability: Mutability,
    pub case_semantics: CaseSemantics,
}

impl Capabilities {
    pub fn join_branches(self, other: Self) -> Self {
        Self {
            mutability: self.mutability.join(other.mutability),
            case_semantics: self.case_semantics.join(other.case_semantics),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_key_domain_separation_non_commutativity_and_layout() {
        let base = NodeKey::ROOT_SEED.derive_bytes(b"game.bin");
        let raw_branch = base.derive(1);
        let xor_branch = base.derive(2);
        assert_ne!(raw_branch, xor_branch);
        assert!(raw_branch.as_u64() > 1);
        assert!(xor_branch.as_u64() > 1);

        // Order matters: /a/b != /b/a
        assert_ne!(
            NodeKey::ROOT_SEED.derive(10).derive(20),
            NodeKey::ROOT_SEED.derive(20).derive(10)
        );
        // Deterministic
        assert_eq!(
            NodeKey::ROOT_SEED.derive_bytes(b"game.bin").derive(1),
            raw_branch
        );
        assert_eq!(std::mem::size_of::<NodeKey>(), 8);
    }

    #[test]
    fn capability_lattice_preserves_mixed() {
        assert_eq!(
            Mutability::ReadOnly.join(Mutability::Writable),
            Mutability::Partial
        );
        assert_eq!(
            CaseSemantics::CaseSensitive.join(CaseSemantics::CaseInsensitive),
            CaseSemantics::Mixed
        );
    }

    #[test]
    fn timestamp_niche_and_single_source_fingerprint() {
        assert_eq!(std::mem::size_of::<Timestamp>(), 16);
        assert_eq!(std::mem::size_of::<Option<Timestamp>>(), 16);
        assert_eq!(
            std::mem::size_of::<crate::IoCtx>(),
            std::mem::size_of::<usize>()
        );
        let ts = Timestamp::new(1_700_000_000, 123_456_789);
        assert_eq!(ts.secs(), 1_700_000_000);
        assert_eq!(ts.nanos(), 123_456_789);
        assert_eq!(Timestamp::new(1, 2_000_000_000).nanos(), 999_999_999);

        let key = NodeKey::ROOT_SEED.derive(1);
        let meta = NodeMeta {
            key,
            canonical_name: Arc::from("a.bin"),
            kind: NodeKind::Blob(
                BlobMeta {
                    size: Some(1024),
                    transform_hash: 0,
                }
                .with_transform_tag(0xDEAD),
            ),
            timestamps: Timestamps {
                modified: Some(ts),
                ..Timestamps::default()
            },
            readonly_attr: false,
            attrs: node_attrs_from_pairs([("cri.subkey", "0x35ef")]),
        };
        assert_eq!(meta.attr("cri.subkey"), Some("0x35ef"));
        assert_eq!(meta.attr("missing"), None);
        assert_ne!(meta.attrs_hash(), 0);
        assert_eq!(meta.blob_size(), Some(1024));
        let ft = ts.to_windows_filetime();
        assert_eq!(
            Timestamp::from_windows_filetime(ft),
            Some(Timestamp::new(1_700_000_000, 123_456_700))
        );
        // Windows `SystemTime` has 100ns (FILETIME) granularity, while Unix has 1ns granularity.
        let st_ts = Timestamp::new(1_700_000_000, 123_456_700);
        assert_eq!(Timestamp::from_system_time(st_ts.to_system_time()), st_ts);
        let fp = meta.blob_fingerprint().unwrap();
        assert_eq!(fp.key, key);
        assert_eq!(fp.size, Some(1024));
        assert_eq!(fp.modified, Some(ts));
        assert_ne!(fp.transform_hash, 0);
    }
}
