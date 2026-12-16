//! Pluggable container driver traits (`ArchiveFormat`, `ArchiveToc`) and [`ArchiveRegistry`].

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anymount_core::{
    BlobFingerprint, BlobPlan, IoCtx, MaybeAsync, NodeKey, Timestamps, VfsError, VfsResult,
};
use path_charset::{CharsetDetector, CharsetPolicy};

use crate::cache::{
    DecodedEntryCache, PasswordProbeCache, PasswordProbeKey, PasswordProbeState,
};
use crate::tree::{ArchiveEntryMeta, ArchiveTree, DuplicateEntryPolicy};

const DOMAIN_PASSWORD_LIST: u64 = 0x5041_5353_504F_4F4C; // "PASSPOOL"
const DOMAIN_FORMAT_OPTIONS: u64 = 0x464D_544F_5054_5331; // "FMTOPTS1"
const MAX_PASSWORD_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PASSWORD_CANDIDATES: usize = 10_000;

/// One enumerated choice for a format-specific option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatOptionChoice {
    pub value: String,
    pub label: String,
}

impl FormatOptionChoice {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
        }
    }
}

/// Self-describing schema entry for a format-specific option exposed by an [`ArchiveFormat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatOptionSpec {
    pub key: String,
    pub label: String,
    pub description: String,
    pub default: String,
    pub choices: Vec<FormatOptionChoice>,
}

/// Format-namespaced key/value option table (`format_id -> { key -> value }`).
///
/// Keeps `anymount-archive` format-agnostic while letting individual [`ArchiveFormat`] drivers
/// accept typed per-format options at node or `[[rules]]` scope.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormatOptionMap {
    inner: BTreeMap<String, BTreeMap<String, String>>,
}

impl FormatOptionMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_map(raw: BTreeMap<String, BTreeMap<String, String>>) -> Self {
        let mut inner = BTreeMap::new();
        for (fmt_id, kv) in raw {
            if !kv.is_empty() {
                inner.insert(fmt_id.to_ascii_lowercase(), kv);
            }
        }
        Self { inner }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn insert(
        &mut self,
        format_id: impl Into<String>,
        key: impl Into<String>,
        value: impl Into<String>,
    ) {
        self.inner
            .entry(format_id.into().to_ascii_lowercase())
            .or_default()
            .insert(key.into(), value.into());
    }

    pub fn get(&self, format_id: &str, key: &str) -> Option<&str> {
        self.inner
            .get(&format_id.to_ascii_lowercase())
            .and_then(|m| m.get(key))
            .map(String::as_str)
    }

    pub fn for_format(&self, format_id: &str) -> Option<&BTreeMap<String, String>> {
        self.inner.get(&format_id.to_ascii_lowercase())
    }

    /// Merges per-format option overrides from `patch` key-by-key on top of `self`.
    pub fn merge_from(&mut self, patch: &Self) {
        for (fmt_id, kv) in &patch.inner {
            let entry = self.inner.entry(fmt_id.clone()).or_default();
            for (k, v) in kv {
                entry.insert(k.clone(), v.clone());
            }
        }
    }

    /// Stable 64-bit hash of options configured for `format_id` (`0` when none are set).
    pub fn hash_for_format(&self, format_id: &str) -> u64 {
        let Some(kv) = self.for_format(format_id) else {
            return 0;
        };
        if kv.is_empty() {
            return 0;
        }
        let mut key = NodeKey::ROOT_SEED
            .derive(DOMAIN_FORMAT_OPTIONS)
            .derive_bytes(format_id.to_ascii_lowercase().as_bytes());
        for (k, v) in kv {
            key = key
                .derive(k.len() as u64)
                .derive_bytes(k.as_bytes())
                .derive(v.len() as u64)
                .derive_bytes(v.as_bytes());
        }
        key.as_u64()
    }
}

/// Ordered, deduplicated password candidate list with a stable domain-separated hash.
///
/// `Debug` prints only the candidate count and never leaks plaintext passwords into logs.
#[derive(Clone)]
pub struct PasswordList {
    candidates: Arc<[Arc<str>]>,
    pool_hash: u64,
}

impl Default for PasswordList {
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Debug for PasswordList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PasswordList")
            .field("count", &self.candidates.len())
            .finish()
    }
}

impl PartialEq for PasswordList {
    fn eq(&self, other: &Self) -> bool {
        self.pool_hash == other.pool_hash && self.candidates.len() == other.candidates.len()
    }
}

impl Eq for PasswordList {}

impl PasswordList {
    pub fn empty() -> Self {
        Self {
            candidates: Arc::from([]),
            pool_hash: 0,
        }
    }

    pub fn from_single(password: Option<impl Into<Arc<str>>>) -> Self {
        match password.map(Into::into).filter(|s| !s.is_empty()) {
            Some(pw) => Self::new([pw]),
            None => Self::empty(),
        }
    }

    pub fn new<I, S>(iter: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<Arc<str>>,
    {
        let mut dedup: Vec<Arc<str>> = Vec::new();
        for item in iter {
            let s: Arc<str> = item.into();
            if s.is_empty() || dedup.iter().any(|existing| existing.as_ref() == s.as_ref()) {
                continue;
            }
            dedup.push(s);
            if dedup.len() >= MAX_PASSWORD_CANDIDATES {
                break;
            }
        }
        if dedup.is_empty() {
            return Self::empty();
        }
        let mut key = NodeKey::ROOT_SEED.derive(DOMAIN_PASSWORD_LIST);
        for pw in &dedup {
            key = key.derive(pw.len() as u64).derive_bytes(pw.as_bytes());
        }
        Self {
            candidates: Arc::from(dedup),
            pool_hash: key.as_u64(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    #[inline]
    pub fn as_slice(&self) -> &[Arc<str>] {
        &self.candidates
    }

    #[inline]
    pub fn primary(&self) -> Option<&Arc<str>> {
        self.candidates.first()
    }

    #[inline]
    pub fn pool_hash(&self) -> u64 {
        self.pool_hash
    }
}

/// Resolves a `password_file` path: absolute paths stay as-is, relative paths anchor to
/// `home_dir` when available (preventing daemon CWD drift).
pub fn resolve_password_file_path(raw: &str, home_dir: Option<&Path>) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else if let Some(home) = home_dir {
        home.join(p)
    } else {
        p
    }
}

/// Loads one-password-per-line UTF-8 file (skipping empty lines, trimming trailing `\r`/`\n`).
/// Returns `(passwords, content_hash)` for deterministic hot-reload fingerprinting.
pub fn load_password_file(path: &Path) -> Result<(Vec<String>, u64), String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("failed to stat password_file '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "password_file '{}' is not a regular file",
            path.display()
        ));
    }
    if meta.len() > MAX_PASSWORD_FILE_BYTES {
        return Err(format!(
            "password_file '{}' exceeds {} MiB limit",
            path.display(),
            MAX_PASSWORD_FILE_BYTES / (1024 * 1024)
        ));
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read password_file '{}': {e}", path.display()))?;
    let content_hash = NodeKey::ROOT_SEED
        .derive(DOMAIN_PASSWORD_LIST)
        .derive_bytes(raw.as_bytes())
        .as_u64();
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            continue;
        }
        out.push(trimmed.to_string());
        if out.len() >= MAX_PASSWORD_CANDIDATES {
            break;
        }
    }
    Ok((out, content_hash))
}

/// Shared two-phase password-pool probing helper with positive hit caching and negative exhaustion
/// caching (cancellation-safe: cancelled probes are never negative-cached).
///
/// - When `try_empty_first` is `true` (e.g. TOC header opening), unencrypted archives succeed on
///   the first call with `None` and zero KDF overhead.
/// - When `try_empty_first` is `false` (already-known encrypted block/member), only candidates
///   from `passwords` are tried.
pub fn probe_password_pool<T, F>(
    fingerprint: BlobFingerprint,
    passwords: &PasswordList,
    cache: &PasswordProbeCache,
    ctx: &IoCtx,
    try_empty_first: bool,
    mut try_open: F,
) -> VfsResult<(T, Option<Arc<str>>)>
where
    F: FnMut(Option<&str>) -> VfsResult<T>,
{
    ctx.cancel.check()?;
    if passwords.is_empty() {
        if try_empty_first {
            let val = try_open(None)?;
            return Ok((val, None));
        }
        return Err(VfsError::new(
            anymount_core::VfsErrorKind::PermissionDenied,
            "archive is encrypted and no password was configured",
        ));
    }

    let key = PasswordProbeKey {
        archive: fingerprint,
        pool_hash: passwords.pool_hash(),
    };

    if let Some(cached) = cache.get(key) {
        match cached {
            PasswordProbeState::Matched(pw) => {
                match try_open(Some(pw.as_ref())) {
                    Ok(val) => return Ok((val, Some(pw))),
                    Err(e) if e.kind() == anymount_core::VfsErrorKind::PermissionDenied => {
                        // Fall through to full re-probe (e.g. per-member password difference).
                    }
                    Err(e) => return Err(e),
                }
            }
            PasswordProbeState::Exhausted => {
                return Err(VfsError::new(
                    anymount_core::VfsErrorKind::PermissionDenied,
                    "no matching password in configured password pool (cached)",
                ));
            }
        }
    }

    if try_empty_first {
        match try_open(None) {
            Ok(val) => return Ok((val, None)),
            Err(e) if e.kind() == anymount_core::VfsErrorKind::PermissionDenied => {}
            Err(e) => return Err(e),
        }
    }

    let mut last_denied: Option<VfsError> = None;
    for cand in passwords.as_slice() {
        ctx.cancel.check()?;
        match try_open(Some(cand.as_ref())) {
            Ok(val) => {
                cache.insert(key, PasswordProbeState::Matched(Arc::clone(cand)));
                return Ok((val, Some(Arc::clone(cand))));
            }
            Err(e) if e.kind() == anymount_core::VfsErrorKind::Cancelled => return Err(e),
            Err(e) if e.kind() == anymount_core::VfsErrorKind::PermissionDenied => {
                last_denied = Some(e);
            }
            Err(e) => return Err(e),
        }
    }

    cache.insert(key, PasswordProbeState::Exhausted);
    Err(last_denied.unwrap_or_else(|| {
        VfsError::new(
            anymount_core::VfsErrorKind::PermissionDenied,
            "no matching password in configured password pool",
        )
    }))
}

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
    pub passwords: PasswordList,
    pub password_cache: Arc<PasswordProbeCache>,
    pub memory_limit_bytes: u64,
    pub solid_order_grace: Duration,
    pub decode_pool: Arc<DecodedEntryCache>,
    pub format_options: Arc<FormatOptionMap>,
}

impl ArchiveParseOpts {
    /// Returns the first configured password candidate, if any.
    #[inline]
    pub fn primary_password(&self) -> Option<&str> {
        self.passwords.primary().map(AsRef::as_ref)
    }
}

impl fmt::Debug for ArchiveParseOpts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveParseOpts")
            .field("duplicate_policy", &self.duplicate_policy)
            .field("encoding", &self.encoding)
            .field("passwords_count", &self.passwords.len())
            .field("memory_limit_bytes", &self.memory_limit_bytes)
            .field("solid_order_grace", &self.solid_order_grace)
            .field("format_options", &self.format_options)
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

    /// Optional format-specific option descriptors surfaced in schema/WebUI.
    fn format_option_specs(&self) -> Vec<FormatOptionSpec> {
        Vec::new()
    }

    /// Validates format-specific key/value options under `format_options.<id>`.
    fn validate_format_options(&self, opts: &BTreeMap<String, String>) -> Result<(), String> {
        if let Some(first_key) = opts.keys().next() {
            return Err(format!(
                "format '{}' does not accept format_options (unexpected key '{first_key}')",
                self.id()
            ));
        }
        Ok(())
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
