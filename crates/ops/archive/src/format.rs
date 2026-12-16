//! Pluggable container driver traits (`ArchiveFormat`, `ArchiveToc`) and [`ArchiveRegistry`].

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anymount_core::{
    BlobFingerprint, BlobPlan, IoCtx, MaybeAsync, Timestamps, VfsError, VfsResult,
};
use path_charset::{CharsetDetector, CharsetPolicy};

use crate::cache::DecodedEntryCache;
use crate::tree::{ArchiveEntryMeta, ArchiveTree, DuplicateEntryPolicy};

/// Companion (sibling) blob resolved in the same parent directory as an archive.
#[derive(Clone)]
pub struct SiblingBlob {
    pub plan: BlobPlan,
    pub name: Arc<str>,
    pub size: u64,
    pub fingerprint: BlobFingerprint,
}

impl fmt::Debug for SiblingBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SiblingBlob")
            .field("name", &self.name)
            .field("size", &self.size)
            .field("fingerprint", &self.fingerprint)
            .finish()
    }
}

/// Companion-file dependency recorded on a cached [`ArchiveToc`].
///
/// `fingerprint: None` records a negative lookup (the companion file did not exist when the TOC
/// was parsed), so creating the companion file later invalidates the cached TOC cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiblingDep {
    pub name: Arc<str>,
    pub fingerprint: Option<BlobFingerprint>,
}

/// Validates that `name` is a single safe filename segment inside the archive's parent directory
/// (rejecting empty names, `.`, `..`, path separators, and NUL bytes).
pub fn validate_sibling_name(name: &str) -> VfsResult<&str> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(VfsError::invalid_path(format!(
            "sibling name must be a single filename without path separators: '{name}'"
        )));
    }
    Ok(name)
}

/// Read-only companion-file resolver restricted strictly to the archive's immediate parent
/// directory (works identically for top-level upstreams and nested archives inside outer TOCs).
pub trait SiblingResolver: Send + Sync + fmt::Debug {
    /// Opens a companion blob in the same directory as the archive.
    /// Returns `Ok(None)` when the file does not exist or is a directory.
    fn open_sibling(
        &self,
        name: &str,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Option<SiblingBlob>>>;

    /// Lightweight metadata-only fingerprint probe used to validate cached TOC [`SiblingDep`]s
    /// without re-opening or reading the companion blob.
    fn probe_sibling(
        &self,
        name: &str,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Option<BlobFingerprint>>>;
}

/// Synchronously opens a companion sibling file via `resolver` (for cold-path parsers executing
/// inside `blocking::unblock`).
pub fn open_sibling_blocking(
    resolver: &dyn SiblingResolver,
    name: &str,
    ctx: &IoCtx,
) -> VfsResult<Option<SiblingBlob>> {
    ctx.cancel.check()?;
    match resolver.open_sibling(name, ctx).try_into_ready() {
        Ok(res) => res,
        Err(fut) => futures_lite::future::block_on(fut),
    }
}

/// Parameters passed by [`crate::UnpackNode`] to [`ArchiveFormat::parse_toc`].
#[derive(Clone)]
pub struct ArchiveParseOpts {
    pub duplicate_policy: DuplicateEntryPolicy,
    pub encoding: CharsetPolicy,
    pub detector: Arc<dyn CharsetDetector>,
    pub password: Option<Arc<str>>,
    pub memory_limit_bytes: u64,
    pub solid_order_grace: Duration,
    pub decode_pool: Arc<DecodedEntryCache>,
}

impl fmt::Debug for ArchiveParseOpts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveParseOpts")
            .field("duplicate_policy", &self.duplicate_policy)
            .field("encoding", &self.encoding)
            .field("has_password", &self.password.is_some())
            .field("memory_limit_bytes", &self.memory_limit_bytes)
            .field("solid_order_grace", &self.solid_order_grace)
            .finish()
    }
}

/// Format-erased parsed archive Table of Contents cached inside [`crate::ArchivePool`].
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

    /// Opens an entry with access to the archive's scoped companion-file resolver so TOCs that
    /// slice companion blobs can open them lazily on demand without retaining OS handles in
    /// [`crate::ArchivePool`] or freezing one sink's sync/async driver flavor.
    fn open_entry_with_siblings(
        self: Arc<Self>,
        entry: &ArchiveEntryMeta,
        archive_plan: BlobPlan,
        archive_size: u64,
        _siblings: Option<Arc<dyn SiblingResolver>>,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<BlobPlan>> {
        self.open_entry(entry, archive_plan, archive_size, ctx)
    }

    /// Companion files queried while parsing this TOC; checked on TOC cache hit so edits to
    /// companion metadata/data files (e.g. `.acb` / `.awb`) invalidate stale cached TOCs.
    fn sibling_deps(&self) -> &[SiblingDep] {
        &[]
    }

    /// Stable 64-bit hash of [`Self::sibling_deps`] mixed into downstream `BlobMeta::transform_hash`
    /// so `BlockCache`, WebDAV ETags, nested TOCs, and seek indexes invalidate whenever a
    /// companion sibling file changes (returns `0` when there are no sibling dependencies).
    fn sibling_deps_tag(&self) -> u64 {
        0
    }
}

/// Source blob descriptor passed to [`ArchiveFormat::parse_toc`].
#[derive(Clone)]
pub struct ArchiveInput {
    pub plan: BlobPlan,
    pub name: Arc<str>,
    pub size: u64,
    pub fingerprint: BlobFingerprint,
    pub timestamps: Timestamps,
    /// Optional scoped read-only resolver for companion files in the same parent directory.
    pub siblings: Option<Arc<dyn SiblingResolver>>,
}

impl fmt::Debug for ArchiveInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveInput")
            .field("name", &self.name)
            .field("size", &self.size)
            .field("fingerprint", &self.fingerprint)
            .field("timestamps", &self.timestamps)
            .field("has_siblings", &self.siblings.is_some())
            .finish()
    }
}

/// Pluggable archive container codec (`BlobPlan -> ArchiveToc`).
///
/// Format drivers are registered into [`ArchiveRegistry`] and invoked by [`crate::UnpackNode`];
/// they are **not** VFS graph nodes (`FsNode`).
pub trait ArchiveFormat: Send + Sync + fmt::Debug {
    /// Canonical lowercase format ID (e.g. `"zip"`, `"7z"`, `"rar"`, `"cri_afs2"`).
    fn id(&self) -> &str;

    /// Optional human-readable display name (defaults to [`Self::id`]).
    fn display_name(&self) -> &str {
        self.id()
    }

    /// Whether this format is enabled by default when `unpack.formats` is omitted.
    ///
    /// Core general-purpose archive formats (`zip`, `7z`, `rar`) return `true`; specialized
    /// script presets return `false` so they are opt-in and never match unrelated files by accident.
    fn default_enabled(&self) -> bool {
        true
    }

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

/// Open registry of [`ArchiveFormat`] drivers used by [`crate::UnpackNode`] (`type = "unpack"`).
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

    /// Formats enabled by default when `unpack.formats` is omitted.
    pub fn default_formats(&self) -> Vec<Arc<dyn ArchiveFormat>> {
        self.formats
            .values()
            .filter(|f| f.default_enabled())
            .cloned()
            .collect()
    }
}
