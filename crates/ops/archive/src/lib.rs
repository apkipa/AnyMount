//! Shared archive engine (`UnpackNode`), pluggable container driver layer (`ArchiveFormat` /
//! `ArchiveRegistry`), normalized archive tree builder, `BlobPlanReadSeek` read-ahead adapter,
//! and unified bounded TOC + decoded-entry `moka` cache pools for AnyMount.
//!
//! Format drivers (`anymount-op-zip`, `anymount-op-7z`, `anymount-op-rar`, `anymount-op-script`,
//! or third-party crates) are **not** `FsNode`s; they implement [`ArchiveFormat`] and register
//! into [`ArchiveRegistry`]. A single fused [`UnpackNode`] (`type = "unpack"`) dispatches across
//! all enabled formats with magic-first detection, suffix-based zero-I/O directory projection,
//! optional header-magic detection for extensionless archives, shared cache budgets, and
//! arbitrary-order recursive archive nesting (e.g. `outer.7z/inner.zip/deep.rar/file.txt`).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;

use anymount_core::{
    BlobExecutor, BlobFingerprint, BlobMeta, BlobPlan, Capabilities, FsNode, IoCtx, MaybeAsync,
    Mutability, NodeKey, NodeKind, NodeMeta, ReadIntoOut, Timestamps, VfsError, VfsErrorKind,
    VfsPath, VfsPathRef, VfsResult,
};
use anymount_encoding::{CrossEntropyDetector, EncodingDetector, FilenameEncoding};
use moka::sync::Cache;

pub const DEFAULT_TOC_BUDGET: usize = 64 * 1024 * 1024;
pub const DEFAULT_DECODE_BUDGET: usize = 128 * 1024 * 1024;
pub const DEFAULT_DECODE_MEMORY_LIMIT: u64 = 256 * 1024 * 1024;
pub const READ_AHEAD_BYTES: usize = 64 * 1024;
const MAX_SOLID_PREFETCH_BYTES: usize = 32 * 1024 * 1024;

const MAGIC_PROBE_BYTES: usize = 32;
const MAX_NESTED_DEPTH: usize = 16;

/// Policy for handling duplicate normalized paths inside an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(rename_all = "snake_case"))]
pub enum DuplicateEntryPolicy {
    #[default]
    LastWins,
    FirstWins,
    Error,
}

impl DuplicateEntryPolicy {
    pub const fn as_u64(self) -> u64 {
        match self {
            Self::LastWins => 1,
            Self::FirstWins => 2,
            Self::Error => 3,
        }
    }
}

/// Strategy used during directory `list()` / path routing to identify candidate archive blobs.
///
/// Once a candidate blob is actually entered, format selection is **always magic-first** with
/// suffix fallback so renamed/multi-format containers (e.g. `.pak` holding ZIP/7z/RAR) resolve
/// accurately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(rename_all = "snake_case"))]
pub enum DetectMode {
    /// Zero extra I/O during `list()`: candidate blobs are matched strictly by suffix list
    /// (preventing remote I/O storms and preventing `.docx`/`.xlsx`/`.jar` from turning into folders).
    #[default]
    Suffix,
    /// Opt-in header magic probing (first 32 bytes) during `list()` / `lookup()` to expose
    /// extensionless archive blobs directly as directories.
    Magic,
}

/// Normalized per-file metadata stored in [`ArchiveTree`].
#[derive(Debug, Clone)]
pub struct ArchiveEntryMeta {
    /// Format-private entry identifier (typically index into the format's record `Vec`).
    pub entry_id: usize,
    pub path: VfsPath,
    pub size: u64,
    pub timestamps: Timestamps,
}

/// Normalized virtual directory tree built from any archive container.
#[derive(Debug, Clone)]
pub struct ArchiveTree {
    pub entries: BTreeMap<VfsPath, ArchiveEntryMeta>,
    /// Implicit + explicit directory children map (`dir_path -> [(child_name, is_dir)]`).
    pub dirs: HashMap<VfsPath, BTreeMap<Arc<str>, bool>>,
}

impl ArchiveTree {
    pub fn approx_bytes(&self) -> usize {
        self.entries.len() * 160 + self.dirs.len() * 64 + 256
    }
}

/// Shared archive tree builder enforcing Zip Slip rejection, implicit intermediate directory
/// synthesis, and [`DuplicateEntryPolicy`] uniformly across all archive formats.
#[derive(Debug)]
pub struct ArchiveTreeBuilder {
    dup_policy: DuplicateEntryPolicy,
    entries: BTreeMap<VfsPath, ArchiveEntryMeta>,
    dirs: HashMap<VfsPath, BTreeMap<Arc<str>, bool>>,
}

impl ArchiveTreeBuilder {
    pub fn new(dup_policy: DuplicateEntryPolicy) -> Self {
        let mut dirs = HashMap::new();
        dirs.insert(VfsPath::root(), BTreeMap::new());
        Self {
            dup_policy,
            entries: BTreeMap::new(),
            dirs,
        }
    }

    fn ensure_ancestors(&mut self, clean_path: &VfsPath) {
        for anc in clean_path.as_ref().ancestors_top_down() {
            let parent = anc.parent().unwrap_or(VfsPathRef::ROOT).to_owned_path();
            let seg: Arc<str> = Arc::from(anc.file_name().expect("non-root ancestor"));
            self.dirs.entry(parent).or_default().insert(seg, true);
            self.dirs.entry(anc.to_owned_path()).or_default();
        }
    }

    fn parse_safe_path(raw_name: &str) -> VfsResult<VfsPath> {
        let Ok(clean_path) = VfsPath::parse_win32(raw_name) else {
            return Err(VfsError::corrupt_archive(format!(
                "Zip Slip or invalid path in archive: {raw_name}"
            )));
        };
        if let Some(first) = clean_path.as_ref().segments().next() {
            let b = first.as_bytes();
            if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                return Err(VfsError::corrupt_archive(format!(
                    "Windows drive-letter prefix rejected in archive: {raw_name}"
                )));
            }
        }
        Ok(clean_path)
    }

    /// Inserts a directory entry from a raw archive path (validating against Zip Slip).
    pub fn insert_dir(&mut self, raw_name: &str) -> VfsResult<()> {
        let clean_path = Self::parse_safe_path(raw_name)?;
        if clean_path.is_root() {
            return Ok(());
        }
        self.ensure_ancestors(&clean_path);
        let parent = clean_path
            .as_ref()
            .parent()
            .unwrap_or(VfsPathRef::ROOT)
            .to_owned_path();
        let leaf_name: Arc<str> = Arc::from(clean_path.as_ref().file_name().expect("non-root"));
        self.dirs.entry(parent).or_default().insert(leaf_name, true);
        self.dirs.entry(clean_path).or_default();
        Ok(())
    }

    /// Inserts a file entry from a raw archive path, applying [`DuplicateEntryPolicy`].
    /// Returns `Ok(Some(clean_path))` when accepted, or `Ok(None)` when skipped (root or `FirstWins`).
    pub fn insert_file(
        &mut self,
        raw_name: &str,
        entry_id: usize,
        size: u64,
        timestamps: Timestamps,
    ) -> VfsResult<Option<VfsPath>> {
        let clean_path = Self::parse_safe_path(raw_name)?;
        if clean_path.is_root() {
            return Ok(None);
        }

        if self.entries.contains_key(&clean_path) {
            match self.dup_policy {
                DuplicateEntryPolicy::FirstWins => return Ok(None),
                DuplicateEntryPolicy::Error => {
                    return Err(VfsError::corrupt_archive(format!(
                        "duplicate archive entry: {clean_path}"
                    )));
                }
                DuplicateEntryPolicy::LastWins => {}
            }
        }

        self.ensure_ancestors(&clean_path);
        let parent = clean_path
            .as_ref()
            .parent()
            .unwrap_or(VfsPathRef::ROOT)
            .to_owned_path();
        let leaf_name: Arc<str> = Arc::from(clean_path.as_ref().file_name().expect("non-root"));
        self.dirs
            .entry(parent)
            .or_default()
            .insert(leaf_name, false);
        self.entries.insert(
            clean_path.clone(),
            ArchiveEntryMeta {
                entry_id,
                path: clean_path.clone(),
                size,
                timestamps,
            },
        );
        Ok(Some(clean_path))
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub fn finish(self) -> ArchiveTree {
        ArchiveTree {
            entries: self.entries,
            dirs: self.dirs,
        }
    }
}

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
    cache: Cache<DecodedEntryKey, Arc<[u8]>>,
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
            .weigher(|_k: &DecodedEntryKey, data: &Arc<[u8]>| {
                data.len().max(1).min(u32::MAX as usize) as u32
            })
            .build();
        Arc::new(Self {
            budget_bytes,
            cache,
        })
    }

    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    /// Per-read byte budget cap for solid-block batch prefetching (shared by 7z and RAR).
    pub fn solid_prefetch_cap(&self) -> u64 {
        (self.budget_bytes / 2).min(MAX_SOLID_PREFETCH_BYTES) as u64
    }

    pub fn get(&self, key: DecodedEntryKey) -> Option<Arc<[u8]>> {
        if self.budget_bytes == 0 {
            return None;
        }
        self.cache.get(&key)
    }

    pub fn insert(&self, key: DecodedEntryKey, data: Arc<[u8]>) {
        if self.budget_bytes == 0 || data.len() > self.budget_bytes {
            return;
        }
        self.cache.insert(key, data);
    }

    pub fn entry_count(&self) -> u64 {
        self.cache.run_pending_tasks();
        self.cache.entry_count()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TocCacheKey {
    fingerprint: BlobFingerprint,
    options_tag: u64,
}

/// Shared pure-memory concurrent TOC + decoded-entry pool backed by `moka::sync::Cache`,
/// shared across all archive formats inside an [`UnpackNode`] and across multi-Sink compilations
/// via `StatefulRegistry`. Zero OS handles are retained.
pub struct ArchivePool {
    toc_budget_bytes: usize,
    tocs: Cache<TocCacheKey, Arc<dyn ArchiveToc>>,
    decoded: Arc<DecodedEntryCache>,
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
        })
    }

    pub fn with_default_budgets() -> Arc<Self> {
        Self::new(DEFAULT_TOC_BUDGET, DEFAULT_DECODE_BUDGET)
    }

    pub fn decoded(&self) -> &Arc<DecodedEntryCache> {
        &self.decoded
    }

    pub fn decoded_entry_count(&self) -> u64 {
        self.decoded.entry_count()
    }

    fn get_toc(&self, key: TocCacheKey) -> Option<Arc<dyn ArchiveToc>> {
        if self.toc_budget_bytes == 0 {
            return None;
        }
        self.tocs.get(&key)
    }

    fn insert_toc(&self, key: TocCacheKey, toc: Arc<dyn ArchiveToc>) {
        if self.toc_budget_bytes == 0 || toc.approx_bytes() > self.toc_budget_bytes {
            return;
        }
        self.tocs.insert(key, toc);
    }
}

/// Read-ahead `Read + Seek` adapter over any random-access [`BlobPlan`] (local, memfs, XOR,
/// nested archive, remote) for synchronous archive parsers running on `blocking::unblock`.
pub struct BlobPlanReadSeek {
    plan: BlobPlan,
    ctx: IoCtx,
    size: u64,
    pos: u64,
    window_start: u64,
    window: Vec<u8>,
}

impl fmt::Debug for BlobPlanReadSeek {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlobPlanReadSeek")
            .field("size", &self.size)
            .field("pos", &self.pos)
            .finish()
    }
}

impl BlobPlanReadSeek {
    pub fn new(plan: BlobPlan, ctx: IoCtx, size: u64) -> Self {
        Self {
            plan,
            ctx,
            size,
            pos: 0,
            window_start: 0,
            window: Vec::new(),
        }
    }

    fn map_err(e: VfsError) -> io::Error {
        if e.kind() == VfsErrorKind::Cancelled {
            io::Error::new(io::ErrorKind::Interrupted, e.to_string())
        } else {
            io::Error::other(e.to_string())
        }
    }
}

impl Read for BlobPlanReadSeek {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.size {
            return Ok(0);
        }
        if self.ctx.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }

        let win_end = self.window_start.saturating_add(self.window.len() as u64);
        if self.pos >= self.window_start && self.pos < win_end {
            let rel = (self.pos - self.window_start) as usize;
            let n = buf.len().min(self.window.len() - rel);
            buf[..n].copy_from_slice(&self.window[rel..rel + n]);
            self.pos += n as u64;
            return Ok(n);
        }

        let avail = self.size.saturating_sub(self.pos);
        if buf.len() >= READ_AHEAD_BYTES {
            let want = (buf.len() as u64).min(avail) as usize;
            let n = match BlobExecutor::read_into(&self.plan, &self.ctx, self.pos, &mut buf[..want])
                .map_err(Self::map_err)?
            {
                ReadIntoOut::Filled(n) => n,
                ReadIntoOut::Pending(fut) => {
                    let data = futures_lite::future::block_on(fut).map_err(Self::map_err)?;
                    let n = data.len().min(want);
                    buf[..n].copy_from_slice(&data[..n]);
                    n
                }
            };
            self.pos += n as u64;
            return Ok(n);
        }

        let fetch = avail.min(READ_AHEAD_BYTES as u64) as usize;
        let data = futures_lite::future::block_on(BlobExecutor::read_owned(
            &self.plan, &self.ctx, self.pos, fetch,
        ))
        .map_err(Self::map_err)?;
        if data.is_empty() {
            return Ok(0);
        }
        let n = buf.len().min(data.len());
        buf[..n].copy_from_slice(&data[..n]);
        self.window_start = self.pos;
        self.window = data;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for BlobPlanReadSeek {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next: i128 = match pos {
            SeekFrom::Start(off) => off as i128,
            SeekFrom::Current(delta) => (self.pos as i128) + (delta as i128),
            SeekFrom::End(delta) => (self.size as i128) + (delta as i128),
        };
        if next < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before start of archive stream",
            ));
        }
        self.pos = u64::try_from(next).unwrap_or(u64::MAX);
        Ok(self.pos)
    }
}

/// Copies `data[offset..offset + len]` clamped to bounds.
pub fn slice_bytes(data: &[u8], offset: u64, len: usize) -> Vec<u8> {
    let Ok(start) = usize::try_from(offset) else {
        return Vec::new();
    };
    if start >= data.len() {
        return Vec::new();
    }
    let end = start.saturating_add(len).min(data.len());
    data[start..end].to_vec()
}

/// Skips `offset` bytes from a sequential `Read` stream and reads up to `want` bytes,
/// checking cancellation cooperatively on every chunk.
pub fn stream_read_window(
    reader: &mut dyn Read,
    offset: u64,
    want: usize,
    ctx: &IoCtx,
) -> io::Result<Vec<u8>> {
    let mut skip_rem = offset;
    let mut scratch = [0u8; 16 * 1024];
    while skip_rem > 0 {
        if ctx.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let step = (skip_rem as usize).min(scratch.len());
        let n = reader.read(&mut scratch[..step])?;
        if n == 0 {
            return Ok(Vec::new());
        }
        skip_rem -= n as u64;
    }

    let mut out = vec![0u8; want];
    let mut filled = 0;
    while filled < want {
        if ctx.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = reader.read(&mut out[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    out.truncate(filled);
    Ok(out)
}

/// Deterministic non-zero hash tag for an optional archive password (used in TOC cache keys).
pub fn hash_password_tag(password: Option<&str>) -> u64 {
    match password {
        Some(s) if !s.is_empty() => NodeKey::ROOT_SEED.derive_bytes(s.as_bytes()).as_u64(),
        _ => 0,
    }
}

/// Deterministic hash tag for a [`FilenameEncoding`] policy (used in TOC cache keys).
pub fn hash_encoding_tag(encoding: FilenameEncoding) -> u64 {
    match encoding {
        FilenameEncoding::Auto => 0xAE00_0001,
        FilenameEncoding::Fixed(cp) => NodeKey::ROOT_SEED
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

/// Parameters passed by [`UnpackNode`] to [`ArchiveFormat::parse_toc`].
#[derive(Clone)]
pub struct ArchiveParseOpts {
    pub duplicate_policy: DuplicateEntryPolicy,
    pub encoding: FilenameEncoding,
    pub detector: Arc<dyn EncodingDetector>,
    pub password: Option<Arc<str>>,
    pub memory_limit_bytes: u64,
    pub decode_pool: Arc<DecodedEntryCache>,
}

impl fmt::Debug for ArchiveParseOpts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveParseOpts")
            .field("duplicate_policy", &self.duplicate_policy)
            .field("encoding", &self.encoding)
            .field("has_password", &self.password.is_some())
            .field("memory_limit_bytes", &self.memory_limit_bytes)
            .finish()
    }
}

/// Format-erased parsed archive Table of Contents cached inside [`ArchivePool`].
pub trait ArchiveToc: Send + Sync + fmt::Debug {
    fn tree(&self) -> &ArchiveTree;
    fn approx_bytes(&self) -> usize;
    fn open_entry(
        self: Arc<Self>,
        entry: &ArchiveEntryMeta,
        archive_plan: BlobPlan,
        archive_size: u64,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<BlobPlan>>;
}

/// Pluggable container codec driver (e.g. ZIP, 7z, RAR, Rhai script, or third-party format).
///
/// Source blob descriptor passed to [`ArchiveFormat::parse_toc`].
#[derive(Clone)]
pub struct ArchiveInput {
    pub plan: BlobPlan,
    pub name: Arc<str>,
    pub size: u64,
    pub fingerprint: BlobFingerprint,
    pub timestamps: Timestamps,
}

impl fmt::Debug for ArchiveInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveInput")
            .field("name", &self.name)
            .field("size", &self.size)
            .field("fingerprint", &self.fingerprint)
            .field("timestamps", &self.timestamps)
            .finish()
    }
}

/// Pluggable archive container codec (`BlobPlan -> ArchiveToc`).
///
/// Format drivers are registered into [`ArchiveRegistry`] and invoked by [`UnpackNode`];
/// they are **not** VFS graph nodes (`FsNode`).
pub trait ArchiveFormat: Send + Sync + fmt::Debug {
    /// Canonical lowercase format ID (e.g. `"zip"`, `"7z"`, `"rar"`, `"script"`).
    fn id(&self) -> &str;

    /// Default archive filename suffixes (e.g. `vec![".zip".into()]`).
    fn default_suffixes(&self) -> Vec<String>;

    /// Fast magic-byte signature probe on up to the first 32 bytes of a blob.
    fn matches_magic(&self, header: &[u8]) -> bool;

    /// Returns `true` for container formats that legally allow arbitrary preamble bytes before
    /// archive metadata (e.g. SFX ZIP located via EOF EOCD).
    fn can_have_preamble(&self) -> bool {
        false
    }

    /// Stable 64-bit tag mixing format ID + format-relevant options so cache keys & downstream
    /// `transform_hash` invalidate whenever format parameters change.
    fn options_tag(&self, opts: &ArchiveParseOpts) -> u64;

    /// Parse the archive's Table of Contents from a random-access [`ArchiveInput`].
    fn parse_toc(
        &self,
        input: ArchiveInput,
        opts: &ArchiveParseOpts,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Arc<dyn ArchiveToc>>>;
}

/// Open registry of [`ArchiveFormat`] drivers used by [`UnpackNode`] (`type = "unpack"`).
#[derive(Debug, Default, Clone)]
pub struct ArchiveRegistry {
    formats: BTreeMap<String, Arc<dyn ArchiveFormat>>,
}

impl ArchiveRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<F: ArchiveFormat + 'static>(&mut self, format: F) -> &mut Self {
        self.formats
            .insert(format.id().to_ascii_lowercase(), Arc::new(format));
        self
    }

    pub fn with_format<F: ArchiveFormat + 'static>(mut self, format: F) -> Self {
        self.register(format);
        self
    }

    pub fn get(&self, id: &str) -> Option<&Arc<dyn ArchiveFormat>> {
        self.formats.get(&id.to_ascii_lowercase())
    }

    pub fn format_ids(&self) -> Vec<&str> {
        self.formats.keys().map(String::as_str).collect()
    }

    pub fn all_formats(&self) -> Vec<Arc<dyn ArchiveFormat>> {
        self.formats.values().cloned().collect()
    }
}

/// Fused in-place archive unpacker (`FsNode`) dispatching across pluggable [`ArchiveFormat`]
/// drivers with:
/// - Lazy zero-I/O `list()` directory projection in [`DetectMode::Suffix`] (default), or opt-in
///   header probing in [`DetectMode::Magic`];
/// - Magic-first, suffix-fallback driver selection when opening any candidate archive;
/// - Arbitrary-order recursive archive nesting (e.g. `outer.7z/inner.zip/deep.rar/a.txt`);
/// - Unified bounded TOC + decoded-entry `moka` cache ([`ArchivePool`]).
#[derive(Clone)]
pub struct UnpackNode {
    upstream: Arc<dyn FsNode>,
    formats: Arc<[Arc<dyn ArchiveFormat>]>,
    /// Per-format default suffixes (parallel with `formats`) for suffix fallback dispatch.
    format_default_suffixes: Arc<[Vec<String>]>,
    /// Active candidate suffixes checked in `DetectMode::Suffix`.
    suffixes: Arc<[Arc<str>]>,
    match_case: bool,
    recursive: bool,
    detect_mode: DetectMode,
    parse_opts: ArchiveParseOpts,
    pool: Arc<ArchivePool>,
    scope_tag: u64,
}

impl fmt::Debug for UnpackNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ids: Vec<&str> = self.formats.iter().map(|fmt| fmt.id()).collect();
        f.debug_struct("UnpackNode")
            .field("formats", &ids)
            .field("suffixes", &self.suffixes)
            .field("recursive", &self.recursive)
            .field("detect_mode", &self.detect_mode)
            .field("parse_opts", &self.parse_opts)
            .finish()
    }
}

impl UnpackNode {
    /// Creates an [`UnpackNode`] enabling all formats currently registered in `formats`.
    pub fn new(
        upstream: Arc<dyn FsNode>,
        formats: Vec<Arc<dyn ArchiveFormat>>,
        pool: Arc<ArchivePool>,
        scope_tag: u64,
    ) -> Self {
        let mut default_sufs = Vec::with_capacity(formats.len());
        let mut union_sufs: Vec<Arc<str>> = Vec::new();
        for f in &formats {
            let sufs = f.default_suffixes();
            for s in &sufs {
                if !union_sufs
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(s))
                {
                    union_sufs.push(Arc::from(s.as_str()));
                }
            }
            default_sufs.push(sufs);
        }

        let decode_pool = Arc::clone(pool.decoded());
        Self {
            upstream,
            formats: Arc::from(formats),
            format_default_suffixes: Arc::from(default_sufs),
            suffixes: Arc::from(union_sufs),
            match_case: false,
            recursive: true,
            detect_mode: DetectMode::Suffix,
            parse_opts: ArchiveParseOpts {
                duplicate_policy: DuplicateEntryPolicy::LastWins,
                encoding: FilenameEncoding::Auto,
                detector: CrossEntropyDetector::arc(),
                password: None,
                memory_limit_bytes: DEFAULT_DECODE_MEMORY_LIMIT,
                decode_pool,
            },
            pool,
            scope_tag,
        }
    }

    pub fn from_registry(
        upstream: Arc<dyn FsNode>,
        registry: &ArchiveRegistry,
        pool: Arc<ArchivePool>,
        scope_tag: u64,
    ) -> Self {
        Self::new(upstream, registry.all_formats(), pool, scope_tag)
    }

    pub fn with_suffixes<I, S>(mut self, suffixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<Arc<str>>,
    {
        let sufs: Vec<Arc<str>> = suffixes.into_iter().map(Into::into).collect();
        self.suffixes = Arc::from(sufs);
        self
    }

    pub fn with_match_case(mut self, match_case: bool) -> Self {
        self.match_case = match_case;
        self
    }

    pub fn with_recursive(mut self, recursive: bool) -> Self {
        self.recursive = recursive;
        self
    }

    pub fn with_detect_mode(mut self, mode: DetectMode) -> Self {
        self.detect_mode = mode;
        self
    }

    pub fn with_duplicate_policy(mut self, policy: DuplicateEntryPolicy) -> Self {
        self.parse_opts.duplicate_policy = policy;
        self
    }

    pub fn with_encoding(mut self, encoding: FilenameEncoding) -> Self {
        self.parse_opts.encoding = encoding;
        self
    }

    pub fn with_password(mut self, password: Option<impl Into<Arc<str>>>) -> Self {
        self.parse_opts.password = password.map(Into::into).filter(|s| !s.is_empty());
        self
    }

    pub fn with_memory_limit_bytes(mut self, bytes: u64) -> Self {
        self.parse_opts.memory_limit_bytes = bytes.max(1024 * 1024);
        self
    }

    fn matches_suffix(&self, name: &str) -> bool {
        self.suffixes
            .iter()
            .any(|s| ends_with_suffix(name, s.as_ref(), self.match_case))
    }

    fn split_first_suffix(&self, path: VfsPathRef<'_>) -> Option<(VfsPath, VfsPath)> {
        let mut cur = VfsPath::root();
        let mut iter = path.segments();
        while let Some(seg) = iter.next() {
            cur = cur.join_segment(seg).ok()?;
            if self.matches_suffix(seg) {
                let mut inner = VfsPath::root();
                for rem in iter {
                    inner = inner.join_segment(rem).ok()?;
                }
                return Some((cur, inner));
            }
        }
        None
    }

    fn entry_key(&self, archive_key: NodeKey, inner: VfsPathRef<'_>) -> NodeKey {
        if inner.is_root() {
            archive_key.derive(self.scope_tag)
        } else {
            archive_key
                .derive(self.scope_tag)
                .derive_bytes(inner.as_str().as_bytes())
        }
    }

    fn matches_any_magic(&self, header: &[u8]) -> bool {
        self.formats.iter().any(|f| f.matches_magic(header))
    }

    /// Selects format driver:
    /// 1. Magic-byte match on header (handles renamed `.pak`/`.zip` containing 7z/RAR).
    /// 2. Default suffix match on archive filename (handles SFX ZIP or script formats without magic).
    /// 3. Single active format fallback.
    fn select_format(&self, archive_name: &str, header: &[u8]) -> Option<Arc<dyn ArchiveFormat>> {
        if let Some(f) = self.formats.iter().find(|f| f.matches_magic(header)) {
            return Some(Arc::clone(f));
        }
        for (idx, sufs) in self.format_default_suffixes.iter().enumerate() {
            if sufs
                .iter()
                .any(|s| ends_with_suffix(archive_name, s, false))
            {
                return Some(Arc::clone(&self.formats[idx]));
            }
        }
        if self.formats.len() == 1 {
            return Some(Arc::clone(&self.formats[0]));
        }
        if let Some(f) = self.formats.iter().find(|f| f.can_have_preamble()) {
            return Some(Arc::clone(f));
        }
        None
    }
}

struct ResolvedArchive {
    archive_meta: NodeMeta,
    archive_plan: BlobPlan,
    archive_size: u64,
    options_tag: u64,
    toc: Arc<dyn ArchiveToc>,
    inner_path: VfsPath,
}

async fn load_toc_for_blob(
    node: &UnpackNode,
    ctx: &IoCtx,
    archive_meta: &NodeMeta,
    archive_plan: &BlobPlan,
) -> VfsResult<(u64, u64, Arc<dyn ArchiveToc>)> {
    let fp = archive_meta.blob_fingerprint().ok_or_else(|| {
        VfsError::new(
            VfsErrorKind::NotADirectory,
            "matched archive path is not a Blob",
        )
    })?;
    let archive_size = archive_meta
        .blob_size()
        .ok_or_else(|| VfsError::corrupt_archive("unpack requires known archive size"))?;

    let probe_len = archive_size.min(MAGIC_PROBE_BYTES as u64) as usize;
    let header = if probe_len > 0 {
        BlobExecutor::read_owned(archive_plan, ctx, 0, probe_len).await?
    } else {
        Vec::new()
    };

    let format = node
        .select_format(&archive_meta.canonical_name, &header)
        .ok_or_else(|| {
            VfsError::corrupt_archive(format!(
                "no registered archive format matched '{}'",
                archive_meta.canonical_name
            ))
        })?;
    let options_tag = format.options_tag(&node.parse_opts);
    let cache_key = TocCacheKey {
        fingerprint: fp,
        options_tag,
    };
    if let Some(cached) = node.pool.get_toc(cache_key) {
        return Ok((archive_size, options_tag, cached));
    }

    let toc = format
        .parse_toc(
            ArchiveInput {
                plan: archive_plan.clone(),
                name: Arc::clone(&archive_meta.canonical_name),
                size: archive_size,
                fingerprint: fp,
                timestamps: archive_meta.timestamps,
            },
            &node.parse_opts,
            ctx,
        )
        .await?;
    node.pool.insert_toc(cache_key, Arc::clone(&toc));
    Ok((archive_size, options_tag, toc))
}

/// Resolves an initial `(archive_path, inner_path)` and descends through any nested archives
/// when `node.recursive == true` (up to `MAX_NESTED_DEPTH`).
///
/// When `stop_at_nested_root == true` (used by `lookup`), stops before parsing the final nested
/// archive's TOC when the path points directly at the nested archive itself (lazy Tree projection).
async fn resolve_archive_chain(
    node: &UnpackNode,
    ctx: &IoCtx,
    first_archive: VfsPath,
    first_inner: VfsPath,
    stop_at_nested_root: bool,
) -> VfsResult<ResolvedArchive> {
    let (mut cur_meta, mut cur_plan) = node
        .upstream
        .open_read(ctx, first_archive.as_ref())
        .await?;
    let (mut cur_size, mut cur_opts_tag, mut cur_toc) =
        load_toc_for_blob(node, ctx, &cur_meta, &cur_plan).await?;
    let mut rem = first_inner;

    if !node.recursive {
        return Ok(ResolvedArchive {
            archive_meta: cur_meta,
            archive_plan: cur_plan,
            archive_size: cur_size,
            options_tag: cur_opts_tag,
            toc: cur_toc,
            inner_path: rem,
        });
    }

    let mut depth = 0usize;
    loop {
        if rem.is_root() {
            break;
        }
        // Find the next nested archive boundary inside `cur_toc`.
        let next_split = match node.detect_mode {
            DetectMode::Suffix => node
                .split_first_suffix(rem.as_ref())
                .filter(|(cand, _)| cur_toc.tree().entries.contains_key(cand)),
            DetectMode::Magic => {
                find_magic_nested_split(node, ctx, &cur_toc, &cur_plan, cur_size, rem.as_ref())
                    .await?
            }
        };

        let Some((nested_entry_path, nested_rem)) = next_split else {
            break;
        };
        if nested_rem.is_root() && stop_at_nested_root {
            break;
        }

        depth += 1;
        if depth > MAX_NESTED_DEPTH {
            return Err(VfsError::corrupt_archive(
                "nested archive depth limit exceeded",
            ));
        }

        let rec = cur_toc
            .tree()
            .entries
            .get(&nested_entry_path)
            .expect("split verified entry exists")
            .clone();
        let next_plan = Arc::clone(&cur_toc)
            .open_entry(&rec, cur_plan.clone(), cur_size, ctx)
            .await?;
        let base_th = cur_meta
            .blob_fingerprint()
            .map(|f| f.transform_hash)
            .unwrap_or(0);
        let next_meta = NodeMeta {
            key: node.entry_key(cur_meta.key, nested_entry_path.as_ref()),
            canonical_name: Arc::from(nested_entry_path.as_ref().file_name().unwrap_or("")),
            kind: NodeKind::Blob(
                BlobMeta {
                    size: Some(rec.size),
                    transform_hash: base_th,
                }
                .with_transform_tag(cur_opts_tag),
            ),
            timestamps: rec.timestamps,
            readonly_attr: true,
        };

        let (next_size, next_opts_tag, next_toc) =
            load_toc_for_blob(node, ctx, &next_meta, &next_plan).await?;
        cur_meta = next_meta;
        cur_plan = next_plan;
        cur_size = next_size;
        cur_opts_tag = next_opts_tag;
        cur_toc = next_toc;
        rem = nested_rem;
    }

    Ok(ResolvedArchive {
        archive_meta: cur_meta,
        archive_plan: cur_plan,
        archive_size: cur_size,
        options_tag: cur_opts_tag,
        toc: cur_toc,
        inner_path: rem,
    })
}

async fn find_magic_nested_split(
    node: &UnpackNode,
    ctx: &IoCtx,
    toc: &Arc<dyn ArchiveToc>,
    archive_plan: &BlobPlan,
    archive_size: u64,
    rem: VfsPathRef<'_>,
) -> VfsResult<Option<(VfsPath, VfsPath)>> {
    let mut prefix = VfsPath::root();
    let mut iter = rem.segments();
    while let Some(seg) = iter.next() {
        prefix = prefix.join_segment(seg)?;
        if let Some(rec) = toc.tree().entries.get(&prefix) {
            let entry_plan = Arc::clone(toc)
                .open_entry(rec, archive_plan.clone(), archive_size, ctx)
                .await?;
            let probe_len = rec.size.min(MAGIC_PROBE_BYTES as u64) as usize;
            let hdr = if probe_len > 0 {
                BlobExecutor::read_owned(&entry_plan, ctx, 0, probe_len).await?
            } else {
                Vec::new()
            };
            if node.matches_any_magic(&hdr) {
                let mut rest = VfsPath::root();
                for s in iter {
                    rest = rest.join_segment(s)?;
                }
                return Ok(Some((prefix, rest)));
            }
            return Ok(None);
        }
    }
    Ok(None)
}

async fn find_magic_upstream_split(
    node: &UnpackNode,
    ctx: &IoCtx,
    path: VfsPathRef<'_>,
) -> VfsResult<Option<(VfsPath, VfsPath)>> {
    let mut prefix = VfsPath::root();
    let mut iter = path.segments();
    while let Some(seg) = iter.next() {
        prefix = prefix.join_segment(seg)?;
        match node.upstream.lookup(ctx, prefix.as_ref()).await {
            Ok(meta) if meta.is_blob() => {
                let (_, plan) = node.upstream.open_read(ctx, prefix.as_ref()).await?;
                let probe_len = meta
                    .blob_size()
                    .unwrap_or(MAGIC_PROBE_BYTES as u64)
                    .min(MAGIC_PROBE_BYTES as u64) as usize;
                let hdr = if probe_len > 0 {
                    BlobExecutor::read_owned(&plan, ctx, 0, probe_len).await?
                } else {
                    Vec::new()
                };
                if node.matches_any_magic(&hdr) {
                    let mut rest = VfsPath::root();
                    for s in iter {
                        rest = rest.join_segment(s)?;
                    }
                    return Ok(Some((prefix, rest)));
                }
                return Ok(None);
            }
            Ok(_) => continue,
            Err(_) => return Ok(None),
        }
    }
    Ok(None)
}

fn entry_meta_to_node_meta(
    node: &UnpackNode,
    resolved: &ResolvedArchive,
    rec: &ArchiveEntryMeta,
    project_as_nested_tree: bool,
) -> NodeMeta {
    let base_th = resolved
        .archive_meta
        .blob_fingerprint()
        .map(|f| f.transform_hash)
        .unwrap_or(0);
    let kind = if project_as_nested_tree {
        NodeKind::Tree
    } else {
        NodeKind::Blob(
            BlobMeta {
                size: Some(rec.size),
                transform_hash: base_th,
            }
            .with_transform_tag(resolved.options_tag),
        )
    };
    NodeMeta {
        key: node.entry_key(resolved.archive_meta.key, rec.path.as_ref()),
        canonical_name: Arc::from(rec.path.as_ref().file_name().unwrap_or("")),
        kind,
        timestamps: rec.timestamps,
        readonly_attr: true,
    }
}

impl FsNode for UnpackNode {
    fn capabilities(&self) -> Capabilities {
        let mut caps = self.upstream.capabilities();
        caps.mutability = Mutability::ReadOnly;
        caps
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }

        if self.detect_mode == DetectMode::Suffix {
            let Some((archive_path, inner_path)) = self.split_first_suffix(path) else {
                let tag = self.scope_tag;
                return self.upstream.lookup(ctx, path).map(move |res| {
                    res.map(|mut m| {
                        m.key = m.key.derive(tag);
                        m
                    })
                });
            };
            if inner_path.is_root() {
                let this = self.clone();
                return self
                    .upstream
                    .lookup(ctx, archive_path.as_ref())
                    .map(move |res| {
                        res.map(|mut m| {
                            if m.is_blob() {
                                m.kind = NodeKind::Tree;
                                m.readonly_attr = true;
                            }
                            m.key = this.entry_key(m.key, VfsPathRef::ROOT);
                            m
                        })
                    });
            }

            let this = self.clone();
            let ctx = ctx.clone();
            return MaybeAsync::pending(async move {
                let resolved =
                    resolve_archive_chain(&this, &ctx, archive_path, inner_path, true).await?;
                lookup_inside_resolved(&this, &ctx, &resolved).await
            });
        }

        // DetectMode::Magic
        let this = self.clone();
        let ctx = ctx.clone();
        let owned = path.to_owned_path();
        MaybeAsync::pending(async move {
            let Some((archive_path, inner_path)) =
                find_magic_upstream_split(&this, &ctx, owned.as_ref()).await?
            else {
                let mut m = this.upstream.lookup(&ctx, owned.as_ref()).await?;
                m.key = m.key.derive(this.scope_tag);
                return Ok(m);
            };
            if inner_path.is_root() {
                let mut m = this.upstream.lookup(&ctx, archive_path.as_ref()).await?;
                if m.is_blob() {
                    m.kind = NodeKind::Tree;
                    m.readonly_attr = true;
                }
                m.key = this.entry_key(m.key, VfsPathRef::ROOT);
                return Ok(m);
            }
            let resolved =
                resolve_archive_chain(&this, &ctx, archive_path, inner_path, true).await?;
            lookup_inside_resolved(&this, &ctx, &resolved).await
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

        if self.detect_mode == DetectMode::Suffix {
            let Some((archive_path, inner_path)) = self.split_first_suffix(path) else {
                // Lazy `list()` outside archives: 0 extra I/O, project matching Blob names as Tree.
                let this = self.clone();
                return self.upstream.list(ctx, path, limit).map(move |res| {
                    res.map(|mut v| {
                        for m in &mut v {
                            if m.is_blob() && this.matches_suffix(&m.canonical_name) {
                                m.kind = NodeKind::Tree;
                                m.readonly_attr = true;
                            }
                            m.key = m.key.derive(this.scope_tag);
                        }
                        v
                    })
                });
            };

            let this = self.clone();
            let ctx = ctx.clone();
            return MaybeAsync::pending(async move {
                let resolved =
                    resolve_archive_chain(&this, &ctx, archive_path, inner_path, false).await?;
                list_inside_resolved(&this, &ctx, &resolved, limit).await
            });
        }

        // DetectMode::Magic
        let this = self.clone();
        let ctx = ctx.clone();
        let owned = path.to_owned_path();
        MaybeAsync::pending(async move {
            let Some((archive_path, inner_path)) =
                find_magic_upstream_split(&this, &ctx, owned.as_ref()).await?
            else {
                let mut v = this.upstream.list(&ctx, owned.as_ref(), limit).await?;
                for m in &mut v {
                    ctx.cancel.check()?;
                    if m.is_blob()
                        && let Ok(child_path) = owned.join_segment(&m.canonical_name)
                        && let Ok((_, plan)) =
                            this.upstream.open_read(&ctx, child_path.as_ref()).await
                    {
                        let probe_len = m
                            .blob_size()
                            .unwrap_or(MAGIC_PROBE_BYTES as u64)
                            .min(MAGIC_PROBE_BYTES as u64)
                            as usize;
                        if probe_len > 0
                            && let Ok(hdr) =
                                BlobExecutor::read_owned(&plan, &ctx, 0, probe_len).await
                            && this.matches_any_magic(&hdr)
                        {
                            m.kind = NodeKind::Tree;
                            m.readonly_attr = true;
                        }
                    }
                    m.key = m.key.derive(this.scope_tag);
                }
                return Ok(v);
            };

            let resolved =
                resolve_archive_chain(&this, &ctx, archive_path, inner_path, false).await?;
            list_inside_resolved(&this, &ctx, &resolved, limit).await
        })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }

        if self.detect_mode == DetectMode::Suffix {
            let Some((archive_path, inner_path)) = self.split_first_suffix(path) else {
                let tag = self.scope_tag;
                return self.upstream.open_read(ctx, path).map(move |res| {
                    res.map(|(mut m, plan)| {
                        m.key = m.key.derive(tag);
                        (m, plan)
                    })
                });
            };
            if inner_path.is_root() {
                return MaybeAsync::ready(Err(VfsError::new(
                    VfsErrorKind::IsADirectory,
                    "archive root is projected as a directory",
                )));
            }

            let this = self.clone();
            let ctx = ctx.clone();
            return MaybeAsync::pending(async move {
                let resolved =
                    resolve_archive_chain(&this, &ctx, archive_path, inner_path, false).await?;
                open_inside_resolved(&this, &ctx, &resolved).await
            });
        }

        // DetectMode::Magic
        let this = self.clone();
        let ctx = ctx.clone();
        let owned = path.to_owned_path();
        MaybeAsync::pending(async move {
            let Some((archive_path, inner_path)) =
                find_magic_upstream_split(&this, &ctx, owned.as_ref()).await?
            else {
                let (mut m, plan) = this.upstream.open_read(&ctx, owned.as_ref()).await?;
                m.key = m.key.derive(this.scope_tag);
                return Ok((m, plan));
            };
            if inner_path.is_root() {
                return Err(VfsError::new(
                    VfsErrorKind::IsADirectory,
                    "archive root is projected as a directory",
                ));
            }
            let resolved =
                resolve_archive_chain(&this, &ctx, archive_path, inner_path, false).await?;
            open_inside_resolved(&this, &ctx, &resolved).await
        })
    }
}

async fn is_nested_entry_archive(
    node: &UnpackNode,
    ctx: &IoCtx,
    resolved: &ResolvedArchive,
    rec: &ArchiveEntryMeta,
) -> bool {
    if !node.recursive {
        return false;
    }
    match node.detect_mode {
        DetectMode::Suffix => rec
            .path
            .as_ref()
            .file_name()
            .is_some_and(|n| node.matches_suffix(n)),
        DetectMode::Magic => {
            if rec.size == 0 {
                return false;
            }
            let Ok(entry_plan) = Arc::clone(&resolved.toc)
                .open_entry(rec, resolved.archive_plan.clone(), resolved.archive_size, ctx)
                .await
            else {
                return false;
            };
            let probe_len = rec.size.min(MAGIC_PROBE_BYTES as u64) as usize;
            match BlobExecutor::read_owned(&entry_plan, ctx, 0, probe_len).await {
                Ok(hdr) => node.matches_any_magic(&hdr),
                Err(_) => false,
            }
        }
    }
}

async fn lookup_inside_resolved(
    node: &UnpackNode,
    ctx: &IoCtx,
    resolved: &ResolvedArchive,
) -> VfsResult<NodeMeta> {
    let inner = &resolved.inner_path;
    let tree = resolved.toc.tree();
    if let Some(rec) = tree.entries.get(inner) {
        let as_tree = is_nested_entry_archive(node, ctx, resolved, rec).await;
        return Ok(entry_meta_to_node_meta(node, resolved, rec, as_tree));
    }
    if tree.dirs.contains_key(inner) {
        let name: Arc<str> = Arc::from(inner.as_ref().file_name().unwrap_or(""));
        return Ok(NodeMeta {
            key: node.entry_key(resolved.archive_meta.key, inner.as_ref()),
            canonical_name: name,
            kind: NodeKind::Tree,
            timestamps: resolved.archive_meta.timestamps,
            readonly_attr: true,
        });
    }
    Err(VfsError::not_found(format!(
        "entry not found in archive: {inner}"
    )))
}

async fn list_inside_resolved(
    node: &UnpackNode,
    ctx: &IoCtx,
    resolved: &ResolvedArchive,
    limit: Option<usize>,
) -> VfsResult<Vec<NodeMeta>> {
    let inner = &resolved.inner_path;
    let tree = resolved.toc.tree();
    let Some(children) = tree.dirs.get(inner) else {
        if tree.entries.contains_key(inner) {
            return Err(VfsError::new(
                VfsErrorKind::NotADirectory,
                format!("archive entry is a file, not a directory: {inner}"),
            ));
        }
        return Err(VfsError::not_found(format!(
            "directory not found in archive: {inner}"
        )));
    };
    let cap = limit.unwrap_or(usize::MAX);
    let mut out = Vec::with_capacity(children.len().min(cap));
    for (name, &is_dir) in children {
        if out.len() >= cap {
            break;
        }
        ctx.cancel.check()?;
        let child_p = inner.join_segment(name)?;
        if is_dir {
            out.push(NodeMeta {
                key: node.entry_key(resolved.archive_meta.key, child_p.as_ref()),
                canonical_name: Arc::clone(name),
                kind: NodeKind::Tree,
                timestamps: resolved.archive_meta.timestamps,
                readonly_attr: true,
            });
        } else {
            let rec = &tree.entries[&child_p];
            let as_tree = is_nested_entry_archive(node, ctx, resolved, rec).await;
            out.push(entry_meta_to_node_meta(node, resolved, rec, as_tree));
        }
    }
    Ok(out)
}

async fn open_inside_resolved(
    node: &UnpackNode,
    ctx: &IoCtx,
    resolved: &ResolvedArchive,
) -> VfsResult<(NodeMeta, BlobPlan)> {
    let inner = &resolved.inner_path;
    if inner.is_root() {
        return Err(VfsError::new(
            VfsErrorKind::IsADirectory,
            "nested archive root is projected as a directory",
        ));
    }
    let tree = resolved.toc.tree();
    let Some(rec) = tree.entries.get(inner) else {
        if tree.dirs.contains_key(inner) {
            return Err(VfsError::new(
                VfsErrorKind::IsADirectory,
                format!("archive path is a directory: {inner}"),
            ));
        }
        return Err(VfsError::not_found(format!(
            "entry not found in archive: {inner}"
        )));
    };
    if is_nested_entry_archive(node, ctx, resolved, rec).await {
        return Err(VfsError::new(
            VfsErrorKind::IsADirectory,
            "nested archive is projected as a directory",
        ));
    }

    let meta = entry_meta_to_node_meta(node, resolved, rec, false);
    let plan = Arc::clone(&resolved.toc)
        .open_entry(
            rec,
            resolved.archive_plan.clone(),
            resolved.archive_size,
            ctx,
        )
        .await?;
    Ok((meta, plan))
}

#[cfg(feature = "flate")]
mod flate_transform {
    use std::io::Read;

    use anymount_core::{GatherRead, GatherTransform, ReadSpan, VfsError, VfsResult};
    use flate2::read::{DeflateDecoder, ZlibDecoder};

    /// Compression framing supported by [`FlateGatherTransform`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FlateKind {
        RawDeflate,
        Zlib,
    }

    /// Streaming Sans-I/O DEFLATE / Zlib [`GatherTransform`] powered by `flate2` (`zlib-rs`),
    /// discarding prefix bytes through an 8 KiB stack buffer so partial reads never allocate the
    /// full uncompressed payload.
    #[derive(Debug, Clone, Copy)]
    pub struct FlateGatherTransform {
        pub kind: FlateKind,
        pub compressed_span: ReadSpan,
        pub uncompressed_size: u64,
        pub max_gather_bytes: usize,
    }

    impl GatherTransform for FlateGatherTransform {
        fn logical_size(&self) -> u64 {
            self.uncompressed_size
        }

        fn max_gather_bytes(&self) -> usize {
            self.max_gather_bytes
        }

        fn plan_gather(&self, offset: u64, len: usize, out: &mut Vec<GatherRead>) -> VfsResult<()> {
            if len == 0 || offset >= self.uncompressed_size || self.compressed_span.len == 0 {
                return Ok(());
            }
            out.push(GatherRead {
                upstream_idx: 0,
                span: self.compressed_span,
            });
            Ok(())
        }

        fn execute(&self, offset: u64, fetched: &[&[u8]], dst: &mut [u8]) -> VfsResult<usize> {
            if dst.is_empty() || offset >= self.uncompressed_size {
                return Ok(0);
            }
            let compressed = fetched.first().copied().unwrap_or(&[]);
            let max_want = dst
                .len()
                .min(self.uncompressed_size.saturating_sub(offset) as usize);

            match self.kind {
                FlateKind::RawDeflate => {
                    let mut dec = DeflateDecoder::new(compressed);
                    inflate_window(&mut dec, offset, &mut dst[..max_want])
                }
                FlateKind::Zlib => {
                    let mut dec = ZlibDecoder::new(compressed);
                    inflate_window(&mut dec, offset, &mut dst[..max_want])
                }
            }
        }
    }

    fn inflate_window<R: Read>(reader: &mut R, mut skip: u64, dst: &mut [u8]) -> VfsResult<usize> {
        let mut discard = [0u8; 8192];
        while skip > 0 {
            let step = (skip as usize).min(discard.len());
            let n = reader
                .read(&mut discard[..step])
                .map_err(|e| VfsError::corrupt_archive(format!("stream inflate error: {e}")))?;
            if n == 0 {
                return Ok(0);
            }
            skip -= n as u64;
        }

        let mut written = 0usize;
        while written < dst.len() {
            let n = reader
                .read(&mut dst[written..])
                .map_err(|e| VfsError::corrupt_archive(format!("stream inflate error: {e}")))?;
            if n == 0 {
                break;
            }
            written += n;
        }
        Ok(written)
    }

    /// Decompresses an in-memory raw DEFLATE or Zlib payload up to `max_bytes`.
    pub fn decompress_flate_bytes(
        kind: FlateKind,
        compressed: &[u8],
        max_bytes: usize,
    ) -> VfsResult<Vec<u8>> {
        fn read_limited<R: Read>(reader: R, max_bytes: usize, label: &str) -> VfsResult<Vec<u8>> {
            let mut out = Vec::new();
            reader
                .take((max_bytes + 1) as u64)
                .read_to_end(&mut out)
                .map_err(|e| VfsError::corrupt_archive(format!("{label} failed: {e}")))?;
            if out.len() > max_bytes {
                return Err(VfsError::corrupt_archive(format!(
                    "{label} exceeded {max_bytes} byte safety limit"
                )));
            }
            Ok(out)
        }
        match kind {
            FlateKind::RawDeflate => {
                read_limited(DeflateDecoder::new(compressed), max_bytes, "inflate_bytes")
            }
            FlateKind::Zlib => read_limited(ZlibDecoder::new(compressed), max_bytes, "zlib_bytes"),
        }
    }
}

#[cfg(feature = "flate")]
pub use flate_transform::{FlateGatherTransform, FlateKind, decompress_flate_bytes};

#[cfg(feature = "graph")]
mod graph_binding {
    use super::*;
    use anymount_graph::{
        BuildCtx, GraphError, GraphRegistry, NodeFactory, NodeWiring, deserialize_params,
        parse_byte_size, scope_tag_for, toml,
    };
    use serde::Deserialize;

    fn default_true() -> bool {
        true
    }

    fn default_encoding() -> String {
        "auto".to_string()
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct UnpackParams {
        input: String,
        #[serde(default)]
        formats: Option<Vec<String>>,
        #[serde(default)]
        suffixes: Option<Vec<String>>,
        #[serde(default)]
        match_case: bool,
        #[serde(default = "default_true")]
        recursive: bool,
        #[serde(default)]
        detect: DetectMode,
        #[serde(default)]
        password: Option<String>,
        #[serde(default)]
        duplicate_entry: DuplicateEntryPolicy,
        #[serde(default = "default_encoding")]
        encoding: String,
        #[serde(default)]
        toc_budget: Option<String>,
        #[serde(default)]
        decode_budget: Option<String>,
        #[serde(default)]
        memory_limit: Option<String>,
    }

    struct ResolvedUnpackParams {
        formats: Vec<Arc<dyn ArchiveFormat>>,
        suffixes: Option<Vec<String>>,
        encoding: FilenameEncoding,
        toc_budget: usize,
        decode_budget: usize,
        memory_limit_bytes: u64,
    }

    fn validate_params(
        id: &str,
        p: &UnpackParams,
        registry: &ArchiveRegistry,
    ) -> Result<ResolvedUnpackParams, GraphError> {
        let formats = match &p.formats {
            Some(requested) => {
                if requested.is_empty() {
                    return Err(GraphError::InvalidParam {
                        id: id.to_string(),
                        detail: "unpack.formats must not be empty".to_string(),
                    });
                }
                let mut out = Vec::with_capacity(requested.len());
                for fmt_id in requested {
                    let drv = registry.get(fmt_id).ok_or_else(|| GraphError::InvalidParam {
                        id: id.to_string(),
                        detail: format!(
                            "unknown or disabled archive format '{fmt_id}' (registered: {})",
                            registry.format_ids().join(", ")
                        ),
                    })?;
                    out.push(Arc::clone(drv));
                }
                out
            }
            None => {
                let all = registry.all_formats();
                if all.is_empty() {
                    return Err(GraphError::InvalidParam {
                        id: id.to_string(),
                        detail: "no archive formats are registered in ArchiveRegistry".to_string(),
                    });
                }
                all
            }
        };

        if let Some(sufs) = &p.suffixes
            && (sufs.is_empty() || sufs.iter().any(|s| s.is_empty()))
        {
            return Err(GraphError::InvalidParam {
                id: id.to_string(),
                detail: "unpack.suffixes must contain non-empty suffix strings".to_string(),
            });
        }

        let encoding = FilenameEncoding::parse(&p.encoding).map_err(|e| GraphError::InvalidParam {
            id: id.to_string(),
            detail: e.to_string(),
        })?;
        let toc_budget = match &p.toc_budget {
            Some(s) => parse_byte_size(s).map_err(|detail| GraphError::InvalidParam {
                id: id.to_string(),
                detail,
            })? as usize,
            None => DEFAULT_TOC_BUDGET,
        };
        let decode_budget = match &p.decode_budget {
            Some(s) => parse_byte_size(s).map_err(|detail| GraphError::InvalidParam {
                id: id.to_string(),
                detail,
            })? as usize,
            None => DEFAULT_DECODE_BUDGET,
        };
        let memory_limit_bytes = match &p.memory_limit {
            Some(s) => parse_byte_size(s).map_err(|detail| GraphError::InvalidParam {
                id: id.to_string(),
                detail,
            })?,
            None => DEFAULT_DECODE_MEMORY_LIMIT,
        };

        Ok(ResolvedUnpackParams {
            formats,
            suffixes: p.suffixes.clone(),
            encoding,
            toc_budget,
            decode_budget,
            memory_limit_bytes,
        })
    }

    #[derive(Debug)]
    struct UnpackFactory {
        archives: ArchiveRegistry,
    }

    impl NodeFactory for UnpackFactory {
        fn kind(&self) -> &str {
            "unpack"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: UnpackParams = deserialize_params(node_id, params)?;
            validate_params(node_id, &p, &self.archives)?;
            Ok(NodeWiring::single(p.input))
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: UnpackParams = deserialize_params(ctx.node_id, params)?;
            let resolved = validate_params(ctx.node_id, &p, &self.archives)?;
            let pool = ctx.registry.get_or_init_arc(ctx.node_id, || {
                ArchivePool::new(resolved.toc_budget, resolved.decode_budget)
            });
            let mut node = UnpackNode::new(
                ctx.input(&p.input)?,
                resolved.formats,
                pool,
                scope_tag_for(ctx.node_id),
            )
            .with_match_case(p.match_case)
            .with_recursive(p.recursive)
            .with_detect_mode(p.detect)
            .with_duplicate_policy(p.duplicate_entry)
            .with_encoding(resolved.encoding)
            .with_password(p.password.as_deref())
            .with_memory_limit_bytes(resolved.memory_limit_bytes);
            if let Some(sufs) = resolved.suffixes {
                node = node.with_suffixes(sufs);
            }
            Ok(Arc::new(node))
        }
    }

    /// Register the fused `"unpack"` operator factory backed by `archives` into `registry`.
    pub fn register(registry: &mut GraphRegistry, archives: ArchiveRegistry) {
        registry.register_node(UnpackFactory { archives });
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;
