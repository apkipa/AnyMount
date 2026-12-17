//! Fused in-place archive unpacker (`UnpackNode`) supporting pluggable formats, lazy directory
//! projection, magic-first detection, and arbitrary-order recursive archive nesting.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anymount_core::{
    BlobExecutor, BlobFingerprint, BlobMeta, BlobPlan, Capabilities, CaseSemantics, FsNode, IoCtx,
    MaybeAsync, MergePolicy, Mutability, NodeKey, NodeKind, NodeMeta, PathRule, PathRuleSet,
    VfsError, VfsErrorKind, VfsPath, VfsPathRef, VfsResult, VolumeSpace,
};
use path_charset::{CharsetPolicy, CrossEntropyDetector};

use crate::{DEFAULT_DECODE_MEMORY_LIMIT, DEFAULT_SOLID_ORDER_GRACE_MS};
use crate::cache::{ArchivePool, TocCacheKey, TocLoadGuard, ends_with_suffix};
use crate::format::{
    ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveRegistry, ArchiveToc, PasswordList,
    SiblingBlob, SiblingResolver, validate_sibling_name,
};
use crate::tree::{ArchiveDirChild, ArchiveEntryMeta, DetectMode, DuplicateEntryPolicy};

const MAGIC_PROBE_BYTES: usize = 32;
const MAX_NESTED_DEPTH: usize = 16;

type DerivedFormatSuffixes = (Arc<[Vec<String>]>, Arc<[Arc<str>]>);

fn derive_format_suffixes(formats: &[Arc<dyn ArchiveFormat>]) -> DerivedFormatSuffixes {
    let mut default_sufs = Vec::with_capacity(formats.len());
    let mut union_sufs: Vec<Arc<str>> = Vec::new();
    for f in formats {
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
    (Arc::from(default_sufs), Arc::from(union_sufs))
}

/// Effective per-path archive unpacking policy resolved by [`PathRuleSet`].
#[derive(Clone)]
pub struct UnpackPolicy {
    pub enabled: bool,
    pub formats: Arc<[Arc<dyn ArchiveFormat>]>,
    /// Per-format default suffixes (parallel with `formats`) for suffix fallback dispatch.
    format_default_suffixes: Arc<[Vec<String>]>,
    /// Active candidate suffixes checked in `DetectMode::Suffix`.
    suffixes: Arc<[Arc<str>]>,
    pub match_case: bool,
    pub recursive: bool,
    /// True when a matched [`PathRule`] explicitly overrode `recursive`.
    recursive_overridden: bool,
    pub detect_mode: DetectMode,
    pub parse_opts: ArchiveParseOpts,
    /// Content-affecting tag (formats + duplicate policy + encoding + passwords) mixed into
    /// `BlobMeta::transform_hash` so runtime tuning knobs never invalidate downstream caches/ETags.
    pub content_tag: u64,
    /// Full TOC pool cache tag (includes `memory_limit_bytes` and `solid_order_grace`).
    pub toc_cache_tag: u64,
}

impl fmt::Debug for UnpackPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ids: Vec<&str> = self.formats.iter().map(|fmt| fmt.id()).collect();
        f.debug_struct("UnpackPolicy")
            .field("enabled", &self.enabled)
            .field("formats", &ids)
            .field("suffixes", &self.suffixes)
            .field("recursive", &self.recursive)
            .field("detect_mode", &self.detect_mode)
            .field("parse_opts", &self.parse_opts)
            .finish()
    }
}

impl UnpackPolicy {
    fn new(formats: Vec<Arc<dyn ArchiveFormat>>, pool: &Arc<ArchivePool>) -> Self {
        let (format_default_suffixes, suffixes) = derive_format_suffixes(&formats);
        let parse_opts = ArchiveParseOpts {
            duplicate_policy: DuplicateEntryPolicy::LastWins,
            encoding: CharsetPolicy::Auto,
            detector: CrossEntropyDetector::arc(),
            passwords: PasswordList::empty(),
            password_cache: Arc::clone(pool.password_cache()),
            memory_limit_bytes: DEFAULT_DECODE_MEMORY_LIMIT,
            solid_order_grace: Duration::from_millis(DEFAULT_SOLID_ORDER_GRACE_MS),
            decode_pool: Arc::clone(pool.decoded()),
            format_options: Arc::new(crate::FormatOptionMap::new()),
        };
        let formats: Arc<[Arc<dyn ArchiveFormat>]> = Arc::from(formats);
        let (content_tag, toc_cache_tag) = compute_node_tags(&formats, &parse_opts);
        Self {
            enabled: true,
            formats,
            format_default_suffixes,
            suffixes,
            match_case: false,
            recursive: true,
            recursive_overridden: false,
            detect_mode: DetectMode::Suffix,
            parse_opts,
            content_tag,
            toc_cache_tag,
        }
    }

    fn refresh_tags(&mut self) {
        let (content_tag, toc_cache_tag) = compute_node_tags(&self.formats, &self.parse_opts);
        self.content_tag = content_tag;
        self.toc_cache_tag = toc_cache_tag;
    }

    #[inline]
    fn matches_suffix(&self, name: &str) -> bool {
        self.suffixes
            .iter()
            .any(|s| ends_with_suffix(name, s.as_ref(), self.match_case))
    }

    #[inline]
    fn matches_any_magic(&self, header: &[u8]) -> bool {
        self.formats.iter().any(|f| f.matches_magic(header))
    }

    #[inline]
    fn find_format_by_id(&self, id: &str) -> Option<Arc<dyn ArchiveFormat>> {
        self.formats
            .iter()
            .find(|f| f.id().eq_ignore_ascii_case(id))
            .cloned()
    }

    /// Whether a nested entry inside an outer archive (`outer_recursive`) may itself be unpacked.
    /// An explicit `recursive` override on a rule matching the nested entry takes precedence over
    /// the outer archive's `recursive` setting; otherwise it inherits `outer_recursive`.
    #[inline]
    fn allows_nested_unpack(&self, outer_recursive: bool) -> bool {
        if self.recursive_overridden {
            self.recursive
        } else {
            outer_recursive
        }
    }

    /// Selects format driver:
    /// 1. Magic-byte match on header (handles renamed `.pak`/`.zip` containing 7z/RAR).
    /// 2. Default suffix match on archive filename (handles SFX ZIP or script formats without magic).
    /// 3. Single active format fallback / preamble-capable format fallback.
    fn select_format(&self, archive_name: &str, header: &[u8]) -> Option<Arc<dyn ArchiveFormat>> {
        if let Some(f) = self.formats.iter().find(|f| f.matches_magic(header)) {
            return Some(Arc::clone(f));
        }
        for (idx, sufs) in self.format_default_suffixes.iter().enumerate() {
            if sufs.iter().any(|s| ends_with_suffix(archive_name, s, false)) {
                return Some(Arc::clone(&self.formats[idx]));
            }
        }
        if self.formats.len() == 1 {
            return Some(Arc::clone(&self.formats[0]));
        }
        self.formats
            .iter()
            .find(|f| f.can_have_preamble())
            .cloned()
    }
}

/// Per-path override patch applied over [`UnpackNode`]'s base [`UnpackPolicy`].
///
/// `Debug` redacts password values so secrets never leak into logs.
#[derive(Clone, Default)]
pub struct UnpackPolicyPatch {
    pub enabled: Option<bool>,
    pub formats: Option<Arc<[Arc<dyn ArchiveFormat>]>>,
    pub suffixes: Option<Arc<[Arc<str>]>>,
    pub match_case: Option<bool>,
    pub recursive: Option<bool>,
    pub detect_mode: Option<DetectMode>,
    pub duplicate_policy: Option<DuplicateEntryPolicy>,
    pub encoding: Option<CharsetPolicy>,
    pub passwords: Option<PasswordList>,
    pub format_options: Option<crate::FormatOptionMap>,
}

impl fmt::Debug for UnpackPolicyPatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fmt_ids = self
            .formats
            .as_ref()
            .map(|list| list.iter().map(|d| d.id()).collect::<Vec<_>>());
        f.debug_struct("UnpackPolicyPatch")
            .field("enabled", &self.enabled)
            .field("formats", &fmt_ids)
            .field("suffixes", &self.suffixes)
            .field("match_case", &self.match_case)
            .field("recursive", &self.recursive)
            .field("detect_mode", &self.detect_mode)
            .field("duplicate_policy", &self.duplicate_policy)
            .field("encoding", &self.encoding)
            .field("passwords", &self.passwords)
            .field("format_options", &self.format_options)
            .finish()
    }
}

impl MergePolicy for UnpackPolicy {
    type Patch = UnpackPolicyPatch;

    fn apply_patch(&mut self, patch: &Self::Patch) {
        if let Some(enabled) = patch.enabled {
            self.enabled = enabled;
        }
        if let Some(ref fmts) = patch.formats {
            let (default_sufs, union_sufs) = derive_format_suffixes(fmts);
            self.formats = Arc::clone(fmts);
            self.format_default_suffixes = default_sufs;
            if patch.suffixes.is_none() {
                self.suffixes = union_sufs;
            }
        }
        if let Some(ref sufs) = patch.suffixes {
            self.suffixes = Arc::clone(sufs);
        }
        if let Some(mc) = patch.match_case {
            self.match_case = mc;
        }
        if let Some(rec) = patch.recursive {
            self.recursive = rec;
            self.recursive_overridden = true;
        }
        if let Some(dm) = patch.detect_mode {
            self.detect_mode = dm;
        }
        if let Some(dp) = patch.duplicate_policy {
            self.parse_opts.duplicate_policy = dp;
        }
        if let Some(enc) = patch.encoding {
            self.parse_opts.encoding = enc;
        }
        if let Some(ref pws) = patch.passwords {
            self.parse_opts.passwords = pws.clone();
        }
        if let Some(ref fopts) = patch.format_options
            && !fopts.is_empty()
        {
            let mut merged = (*self.parse_opts.format_options).clone();
            merged.merge_from(fopts);
            self.parse_opts.format_options = Arc::new(merged);
        }
        self.refresh_tags();
    }
}

/// Fused in-place archive unpacker (`FsNode`) dispatching across pluggable [`ArchiveFormat`]
/// drivers with:
/// - Lazy zero-I/O `list()` directory projection in [`DetectMode::Suffix`] (default), or opt-in
///   header probing in [`DetectMode::Magic`] (globally or scoped per path via [`PathRuleSet`]);
/// - Magic-first, suffix-fallback driver selection when opening any candidate archive;
/// - Arbitrary-order recursive archive nesting (e.g. `outer.7z/inner.zip/deep.rar/a.txt`);
/// - Cascading per-path policy rules (`enabled`, `formats`, `detect`, `encoding`, `passwords`, ...);
/// - Unified bounded TOC + decoded-entry `moka` cache ([`ArchivePool`]).
#[derive(Clone)]
pub struct UnpackNode {
    upstream: Arc<dyn FsNode>,
    rules: PathRuleSet<UnpackPolicy>,
    /// True if base policy or any rule uses [`DetectMode::Magic`].
    has_magic: bool,
    /// True if any rule explicitly sets `recursive = true`.
    has_recursive_override: bool,
    pool: Arc<ArchivePool>,
    scope_tag: u64,
}

impl fmt::Debug for UnpackNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnpackNode")
            .field("rules", &self.rules)
            .field("has_magic", &self.has_magic)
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
        let base = UnpackPolicy::new(formats, &pool);
        Self {
            upstream,
            rules: PathRuleSet::base_only(base),
            has_magic: false,
            has_recursive_override: false,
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
        Self::new(upstream, registry.default_formats(), pool, scope_tag)
    }

    fn recompute_has_magic(&mut self) {
        self.has_magic = self.rules.base().detect_mode == DetectMode::Magic
            || self
                .rules
                .any_rule(|p| p.detect_mode == Some(DetectMode::Magic));
        self.has_recursive_override = self.rules.any_rule(|p| p.recursive == Some(true));
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.rules.base_mut().enabled = enabled;
        self
    }

    pub fn with_suffixes<I, S>(mut self, suffixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<Arc<str>>,
    {
        self.rules.base_mut().suffixes =
            Arc::from(suffixes.into_iter().map(Into::into).collect::<Vec<_>>());
        self
    }

    pub fn with_match_case(mut self, match_case: bool) -> Self {
        self.rules.base_mut().match_case = match_case;
        self
    }

    pub fn with_recursive(mut self, recursive: bool) -> Self {
        self.rules.base_mut().recursive = recursive;
        self
    }

    pub fn with_detect_mode(mut self, mode: DetectMode) -> Self {
        self.rules.base_mut().detect_mode = mode;
        self.recompute_has_magic();
        self
    }

    pub fn with_duplicate_policy(mut self, policy: DuplicateEntryPolicy) -> Self {
        let base = self.rules.base_mut();
        base.parse_opts.duplicate_policy = policy;
        base.refresh_tags();
        self
    }

    pub fn with_encoding(mut self, encoding: CharsetPolicy) -> Self {
        let base = self.rules.base_mut();
        base.parse_opts.encoding = encoding;
        base.refresh_tags();
        self
    }

    pub fn with_password(mut self, password: Option<impl Into<Arc<str>>>) -> Self {
        let base = self.rules.base_mut();
        base.parse_opts.passwords = PasswordList::from_single(password);
        base.refresh_tags();
        self
    }

    pub fn with_passwords(mut self, passwords: PasswordList) -> Self {
        let base = self.rules.base_mut();
        base.parse_opts.passwords = passwords;
        base.refresh_tags();
        self
    }

    pub fn with_memory_limit_bytes(mut self, bytes: u64) -> Self {
        let base = self.rules.base_mut();
        base.parse_opts.memory_limit_bytes = bytes.max(1024 * 1024);
        base.refresh_tags();
        self
    }

    pub fn with_solid_order_grace(mut self, grace: Duration) -> Self {
        let base = self.rules.base_mut();
        base.parse_opts.solid_order_grace = grace;
        base.refresh_tags();
        self
    }

    pub fn with_format_options(mut self, opts: crate::FormatOptionMap) -> Self {
        let base = self.rules.base_mut();
        base.parse_opts.format_options = Arc::new(opts);
        base.refresh_tags();
        self
    }

    /// Attaches cascading per-path override rules inheriting upstream [`CaseSemantics`].
    pub fn with_rules(mut self, rules: Vec<PathRule<UnpackPolicyPatch>>) -> Result<Self, String> {
        let base = self.rules.base().clone();
        let semantics = self.upstream.capabilities().case_semantics;
        self.rules = PathRuleSet::compile_for_semantics(base, rules, semantics)?;
        self.recompute_has_magic();
        Ok(self)
    }

    fn is_case_insensitive(&self) -> bool {
        self.upstream.capabilities().case_semantics == CaseSemantics::CaseInsensitive
    }

    fn split_first_suffix(&self, path: VfsPathRef<'_>) -> Option<(VfsPath, VfsPath, UnpackPolicy)> {
        let mut cur = VfsPath::root();
        let mut iter = path.segments();
        while let Some(seg) = iter.next() {
            cur = cur.join_segment(seg).ok()?;
            let resolved = self.rules.resolve(cur.as_ref());
            let policy = resolved.as_ref();
            if policy.enabled && policy.matches_suffix(seg) {
                return Some((cur, join_remaining(iter).ok()?, policy.clone()));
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

    fn derive_passthrough_meta(&self, mut m: NodeMeta) -> NodeMeta {
        m.key = m.key.derive(self.scope_tag);
        m
    }

    fn project_archive_root_meta(&self, mut m: NodeMeta) -> NodeMeta {
        if m.is_blob() {
            m.kind = NodeKind::Tree;
            m.readonly_attr = true;
            m.attrs = None;
        }
        m.key = self.entry_key(m.key, VfsPathRef::ROOT);
        m
    }
}

fn compute_node_tags(formats: &[Arc<dyn ArchiveFormat>], opts: &ArchiveParseOpts) -> (u64, u64) {
    let mut content = NodeKey::ROOT_SEED;
    for f in formats {
        content = content.derive_bytes(f.id().as_bytes()).derive(f.options_tag(opts));
    }
    let grace_ns = opts.solid_order_grace.as_nanos();
    let toc_cache = content
        .derive(opts.memory_limit_bytes)
        .derive(grace_ns as u64)
        .derive((grace_ns >> 64) as u64);
    (content.as_u64(), toc_cache.as_u64())
}

fn join_remaining<'a>(iter: impl Iterator<Item = &'a str>) -> VfsResult<VfsPath> {
    let mut rest = VfsPath::root();
    for seg in iter {
        rest = rest.join_segment(seg)?;
    }
    Ok(rest)
}

fn join_vfs_paths(base: &VfsPath, rel: VfsPathRef<'_>) -> VfsResult<VfsPath> {
    if rel.is_root() {
        return Ok(base.clone());
    }
    let mut out = base.clone();
    for seg in rel.segments() {
        out = out.join_segment(seg)?;
    }
    Ok(out)
}

async fn probe_header(
    plan: &BlobPlan,
    ctx: &IoCtx,
    size: Option<u64>,
) -> VfsResult<anymount_core::Bytes> {
    let probe_len = size
        .unwrap_or(MAGIC_PROBE_BYTES as u64)
        .min(MAGIC_PROBE_BYTES as u64) as usize;
    if probe_len == 0 {
        return Ok(anymount_core::Bytes::new());
    }
    BlobExecutor::read_owned(plan, ctx, 0, probe_len).await
}

struct UpstreamSiblingResolver {
    upstream: Arc<dyn FsNode>,
    parent_dir: VfsPath,
}

impl fmt::Debug for UpstreamSiblingResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamSiblingResolver")
            .field("parent_dir", &self.parent_dir)
            .finish()
    }
}

impl SiblingResolver for UpstreamSiblingResolver {
    fn open_sibling(
        &self,
        name: &str,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Option<SiblingBlob>>> {
        let name = match validate_sibling_name(name) {
            Ok(n) => n,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };
        let target = match self.parent_dir.join_segment(name) {
            Ok(p) => p,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };
        self.upstream.open_read(ctx, target.as_ref()).map(|res| match res {
            Ok((meta, plan)) => {
                let Some(fp) = meta.blob_fingerprint() else {
                    return Ok(None);
                };
                let size = meta.blob_size().ok_or_else(|| {
                    VfsError::corrupt_archive("sibling blob has unknown size")
                })?;
                Ok(Some(SiblingBlob {
                    plan,
                    name: meta.canonical_name,
                    size,
                    fingerprint: fp,
                }))
            }
            Err(e)
                if matches!(
                    e.kind(),
                    VfsErrorKind::NotFound | VfsErrorKind::IsADirectory | VfsErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        })
    }

    fn probe_sibling(
        &self,
        name: &str,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Option<anymount_core::BlobFingerprint>>> {
        let name = match validate_sibling_name(name) {
            Ok(n) => n,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };
        let target = match self.parent_dir.join_segment(name) {
            Ok(p) => p,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };
        self.upstream.lookup(ctx, target.as_ref()).map(|res| match res {
            Ok(meta) => Ok(meta.blob_fingerprint()),
            Err(e)
                if matches!(
                    e.kind(),
                    VfsErrorKind::NotFound | VfsErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        })
    }
}

fn derive_entry_key(archive_key: NodeKey, scope_tag: u64, inner: VfsPathRef<'_>) -> NodeKey {
    if inner.is_root() {
        archive_key.derive(scope_tag)
    } else {
        archive_key
            .derive(scope_tag)
            .derive_bytes(inner.as_str().as_bytes())
    }
}

fn derive_entry_blob_meta(
    base_transform_hash: u64,
    content_tag: u64,
    sibling_deps_tag: u64,
    size: u64,
) -> BlobMeta {
    let meta = BlobMeta {
        size: Some(size),
        transform_hash: base_transform_hash,
    }
    .with_transform_tag(content_tag);
    if sibling_deps_tag != 0 {
        meta.with_transform_tag(sibling_deps_tag)
    } else {
        meta
    }
}

fn derive_entry_fingerprint(
    archive_key: NodeKey,
    base_transform_hash: u64,
    scope_tag: u64,
    content_tag: u64,
    sibling_deps_tag: u64,
    rec: &ArchiveEntryMeta,
) -> anymount_core::BlobFingerprint {
    let key = derive_entry_key(archive_key, scope_tag, rec.path.as_ref());
    let bm = derive_entry_blob_meta(base_transform_hash, content_tag, sibling_deps_tag, rec.size);
    anymount_core::BlobFingerprint {
        key,
        size: Some(rec.size),
        modified: rec.timestamps.modified,
        changed: rec.timestamps.changed,
        transform_hash: bm.transform_hash,
    }
}

struct NestedSiblingResolver {
    outer_toc: Arc<dyn ArchiveToc>,
    outer_key: NodeKey,
    outer_transform_hash: u64,
    outer_plan: BlobPlan,
    outer_size: u64,
    outer_siblings: Option<Arc<dyn SiblingResolver>>,
    parent_dir: VfsPath,
    case_insensitive: bool,
    scope_tag: u64,
    content_tag: u64,
}

impl fmt::Debug for NestedSiblingResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NestedSiblingResolver")
            .field("parent_dir", &self.parent_dir)
            .finish()
    }
}

impl NestedSiblingResolver {
    fn entry_fingerprint(&self, rec: &ArchiveEntryMeta) -> anymount_core::BlobFingerprint {
        derive_entry_fingerprint(
            self.outer_key,
            self.outer_transform_hash,
            self.scope_tag,
            self.content_tag,
            self.outer_toc.sibling_deps_tag(),
            rec,
        )
    }
}

impl SiblingResolver for NestedSiblingResolver {
    fn open_sibling(
        &self,
        name: &str,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Option<SiblingBlob>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let name = match validate_sibling_name(name) {
            Ok(n) => n,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };
        let target = match self.parent_dir.join_segment(name) {
            Ok(p) => p,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };
        let Some(rec) = self
            .outer_toc
            .tree()
            .get_entry(&target, self.case_insensitive)
        else {
            return MaybeAsync::ready(Ok(None));
        };
        let fp = self.entry_fingerprint(&rec);
        let size = rec.size;
        let canonical_name: Arc<str> = Arc::from(rec.path.as_ref().file_name().unwrap_or(""));
        Arc::clone(&self.outer_toc)
            .open_entry_with_siblings(
                &rec,
                self.outer_plan.clone(),
                self.outer_size,
                self.outer_siblings.clone(),
                ctx,
            )
            .map(move |res| {
                res.map(|plan| {
                    Some(SiblingBlob {
                        plan,
                        name: canonical_name,
                        size,
                        fingerprint: fp,
                    })
                })
            })
    }

    fn probe_sibling(
        &self,
        name: &str,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Option<anymount_core::BlobFingerprint>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let name = match validate_sibling_name(name) {
            Ok(n) => n,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };
        let target = match self.parent_dir.join_segment(name) {
            Ok(p) => p,
            Err(e) => return MaybeAsync::ready(Err(e)),
        };
        let fp = self
            .outer_toc
            .tree()
            .get_entry(&target, self.case_insensitive)
            .map(|rec| self.entry_fingerprint(&rec));
        MaybeAsync::ready(Ok(fp))
    }
}

async fn sibling_deps_valid(
    toc: &Arc<dyn ArchiveToc>,
    siblings: Option<&Arc<dyn SiblingResolver>>,
    ctx: &IoCtx,
) -> VfsResult<bool> {
    let deps = toc.sibling_deps();
    if deps.is_empty() {
        return Ok(true);
    }
    let Some(resolver) = siblings else {
        return Ok(false);
    };
    for dep in deps {
        let current_fp = resolver.probe_sibling(&dep.name, ctx).await?;
        if current_fp != dep.fingerprint {
            return Ok(false);
        }
    }
    Ok(true)
}

struct ResolvedArchive {
    archive_virtual_path: VfsPath,
    archive_meta: NodeMeta,
    archive_plan: Option<BlobPlan>,
    archive_size: u64,
    toc: Arc<dyn ArchiveToc>,
    siblings: Option<Arc<dyn SiblingResolver>>,
    inner_path: VfsPath,
    policy: UnpackPolicy,
}

async fn ensure_archive_plan<'a>(
    node: &UnpackNode,
    ctx: &IoCtx,
    resolved: &'a mut ResolvedArchive,
) -> VfsResult<&'a BlobPlan> {
    if resolved.archive_plan.is_none() {
        let (_, plan) = node
            .upstream
            .open_read(ctx, resolved.archive_virtual_path.as_ref())
            .await?;
        resolved.archive_plan = Some(plan);
    }
    Ok(resolved
        .archive_plan
        .as_ref()
        .expect("archive_plan initialized above"))
}

async fn try_cached_toc_for_meta(
    node: &UnpackNode,
    ctx: &IoCtx,
    policy: &UnpackPolicy,
    archive_meta: &NodeMeta,
    siblings: Option<&Arc<dyn SiblingResolver>>,
) -> VfsResult<(BlobFingerprint, u64, TocCacheKey, Option<Arc<dyn ArchiveToc>>)> {
    let fp = archive_meta.blob_fingerprint().ok_or_else(|| {
        VfsError::new(
            VfsErrorKind::NotADirectory,
            "matched archive path is not a Blob",
        )
    })?;
    let archive_size = archive_meta
        .blob_size()
        .ok_or_else(|| VfsError::corrupt_archive("unpack requires known archive size"))?;

    // Check TOC cache BEFORE probing the archive header (avoids redundant 32-byte reads on
    // hot outer archives and avoids re-decompressing solid outer archives when resolving paths
    // inside nested archives!).
    let cache_key = TocCacheKey {
        fingerprint: fp,
        options_tag: policy.toc_cache_tag,
    };
    if let Some(cached) = node.pool.get_toc(cache_key)
        && sibling_deps_valid(&cached, siblings, ctx).await?
    {
        return Ok((fp, archive_size, cache_key, Some(cached)));
    }
    Ok((fp, archive_size, cache_key, None))
}

#[allow(clippy::too_many_arguments)]
async fn parse_and_cache_toc(
    node: &UnpackNode,
    ctx: &IoCtx,
    policy: &UnpackPolicy,
    archive_meta: &NodeMeta,
    archive_plan: &BlobPlan,
    fp: BlobFingerprint,
    archive_size: u64,
    cache_key: TocCacheKey,
    siblings: Option<Arc<dyn SiblingResolver>>,
    format_hint: Option<&'static str>,
) -> VfsResult<(u64, Arc<dyn ArchiveToc>)> {
    let format = match format_hint.and_then(|id| policy.find_format_by_id(id)) {
        Some(hinted) => hinted,
        None => {
            let header = probe_header(archive_plan, ctx, Some(archive_size)).await?;
            policy
                .select_format(&archive_meta.canonical_name, &header)
                .ok_or_else(|| {
                    VfsError::corrupt_archive(format!(
                        "no registered archive format matched '{}'",
                        archive_meta.canonical_name
                    ))
                })?
        }
    };

    let toc = format
        .parse_toc(
            ArchiveInput {
                plan: archive_plan.clone(),
                name: Arc::clone(&archive_meta.canonical_name),
                size: archive_size,
                fingerprint: fp,
                timestamps: archive_meta.timestamps,
                siblings,
            },
            &policy.parse_opts,
            ctx,
        )
        .await?;
    node.pool.insert_toc(cache_key, Arc::clone(&toc));
    Ok((archive_size, toc))
}

enum TocLoadGate {
    Hit(Arc<dyn ArchiveToc>),
    Load(Option<TocLoadGuard>),
}

/// Acquires the per-key single-flight gate (when TOC caching is enabled) and re-checks the cache
/// once the lock is held so concurrent cold misses on a large archive parse the TOC only once.
async fn acquire_toc_load_gate(
    node: &UnpackNode,
    ctx: &IoCtx,
    cache_key: TocCacheKey,
    siblings: Option<&Arc<dyn SiblingResolver>>,
) -> VfsResult<TocLoadGate> {
    if node.pool.toc_budget_bytes() == 0 {
        return Ok(TocLoadGate::Load(None));
    }
    let guard = node.pool.lock_toc_load(cache_key, ctx).await?;
    if let Some(toc) = node.pool.peek_toc(cache_key)
        && sibling_deps_valid(&toc, siblings, ctx).await?
    {
        return Ok(TocLoadGate::Hit(toc));
    }
    Ok(TocLoadGate::Load(Some(guard)))
}

#[allow(clippy::too_many_arguments)]
async fn load_toc_for_blob(
    node: &UnpackNode,
    ctx: &IoCtx,
    policy: &UnpackPolicy,
    archive_meta: &NodeMeta,
    archive_plan: &BlobPlan,
    siblings: Option<Arc<dyn SiblingResolver>>,
    format_hint: Option<&'static str>,
) -> VfsResult<(u64, Arc<dyn ArchiveToc>)> {
    let (fp, archive_size, cache_key, cached) =
        try_cached_toc_for_meta(node, ctx, policy, archive_meta, siblings.as_ref()).await?;
    if let Some(toc) = cached {
        return Ok((archive_size, toc));
    }
    let _load_guard = match acquire_toc_load_gate(node, ctx, cache_key, siblings.as_ref()).await? {
        TocLoadGate::Hit(toc) => return Ok((archive_size, toc)),
        TocLoadGate::Load(guard) => guard,
    };
    parse_and_cache_toc(
        node,
        ctx,
        policy,
        archive_meta,
        archive_plan,
        fp,
        archive_size,
        cache_key,
        siblings,
        format_hint,
    )
    .await
}

struct MatchedUpstreamArchive {
    archive_path: VfsPath,
    inner_path: VfsPath,
    policy: UnpackPolicy,
    meta: NodeMeta,
    plan: Option<BlobPlan>,
}

/// Resolves an initial [`MatchedUpstreamArchive`] and descends through any nested
/// archives while `cur_policy.recursive == true` (up to `MAX_NESTED_DEPTH`), evaluating
/// per-path rules against the full virtual path at every level.
async fn resolve_archive_chain(
    node: &UnpackNode,
    ctx: &IoCtx,
    matched: MatchedUpstreamArchive,
    stop_at_nested_root: bool,
) -> VfsResult<ResolvedArchive> {
    let first_parent = matched
        .archive_path
        .as_ref()
        .parent()
        .map(VfsPathRef::to_owned_path)
        .unwrap_or_else(VfsPath::root);
    let first_siblings: Arc<dyn SiblingResolver> = Arc::new(UpstreamSiblingResolver {
        upstream: Arc::clone(&node.upstream),
        parent_dir: first_parent,
    });
    let mut cur_siblings: Option<Arc<dyn SiblingResolver>> = Some(first_siblings);
    let mut cur_virtual_path = matched.archive_path;
    let mut cur_policy = matched.policy;
    let (mut cur_meta, mut cur_plan, mut cur_size, mut cur_toc) = if let Some(plan) = matched.plan {
        let (size, toc) = load_toc_for_blob(
            node,
            ctx,
            &cur_policy,
            &matched.meta,
            &plan,
            cur_siblings.clone(),
            None,
        )
        .await?;
        (matched.meta, Some(plan), size, toc)
    } else {
        // Metadata-only path (`lookup` / `list`): validate fresh `BlobFingerprint` from `lookup`
        // so hot TOC hits avoid opening a data handle (`FILE_READ_DATA`) on the archive.
        let (_, size, missed_key, cached) = try_cached_toc_for_meta(
            node,
            ctx,
            &cur_policy,
            &matched.meta,
            cur_siblings.as_ref(),
        )
        .await?;
        if let Some(toc) = cached {
            (matched.meta, None, size, toc)
        } else {
            // Single-flight gate prevents concurrent requests on a cold large archive from
            // parsing the same TOC in parallel.
            match acquire_toc_load_gate(node, ctx, missed_key, cur_siblings.as_ref()).await? {
                TocLoadGate::Hit(toc) => (matched.meta, None, size, toc),
                TocLoadGate::Load(load_guard) => {
                    let (opened_meta, plan) = node
                        .upstream
                        .open_read(ctx, cur_virtual_path.as_ref())
                        .await?;
                    let opened_fp = opened_meta.blob_fingerprint().ok_or_else(|| {
                        VfsError::new(
                            VfsErrorKind::NotADirectory,
                            "matched archive path is not a Blob",
                        )
                    })?;
                    let opened_size = opened_meta.blob_size().ok_or_else(|| {
                        VfsError::corrupt_archive("unpack requires known archive size")
                    })?;
                    let opened_key = TocCacheKey {
                        fingerprint: opened_fp,
                        options_tag: cur_policy.toc_cache_tag,
                    };
                    let (final_size, toc) = if opened_key == missed_key {
                        parse_and_cache_toc(
                            node,
                            ctx,
                            &cur_policy,
                            &opened_meta,
                            &plan,
                            opened_fp,
                            opened_size,
                            opened_key,
                            cur_siblings.clone(),
                            None,
                        )
                        .await?
                    } else {
                        drop(load_guard);
                        load_toc_for_blob(
                            node,
                            ctx,
                            &cur_policy,
                            &opened_meta,
                            &plan,
                            cur_siblings.clone(),
                            None,
                        )
                        .await?
                    };
                    (opened_meta, Some(plan), final_size, toc)
                }
            }
        }
    };
    let mut rem = matched.inner_path;

    let ci = node.is_case_insensitive();
    let mut depth = 0usize;
    while (cur_policy.recursive || node.has_recursive_override) && !rem.is_root() {
        let next_split = find_nested_split(
            node,
            ctx,
            &cur_virtual_path,
            cur_policy.recursive,
            &cur_toc,
            &mut cur_plan,
            cur_size,
            cur_siblings.as_ref(),
            rem.as_ref(),
            ci,
        )
        .await?;

        let Some((rec, nested_rem, nested_virtual, nested_policy)) = next_split else {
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

        if cur_plan.is_none() {
            let (_, opened_plan) = node
                .upstream
                .open_read(ctx, cur_virtual_path.as_ref())
                .await?;
            cur_plan = Some(opened_plan);
        }
        let cur_plan_ref = cur_plan.as_ref().expect("cur_plan initialized above");

        let nested_entry_path = &rec.path;
        let next_plan = Arc::clone(&cur_toc)
            .open_entry_with_siblings(
                &rec,
                cur_plan_ref.clone(),
                cur_size,
                cur_siblings.clone(),
                ctx,
            )
            .await?;
        let base_th = cur_meta
            .blob_fingerprint()
            .map(|f| f.transform_hash)
            .unwrap_or(0);
        let next_meta = NodeMeta {
            key: derive_entry_key(cur_meta.key, node.scope_tag, nested_entry_path.as_ref()),
            canonical_name: Arc::from(nested_entry_path.as_ref().file_name().unwrap_or("")),
            kind: NodeKind::Blob(derive_entry_blob_meta(
                base_th,
                cur_policy.content_tag,
                cur_toc.sibling_deps_tag(),
                rec.size,
            )),
            timestamps: rec.timestamps,
            readonly_attr: true,
            attrs: rec.attrs.clone(),
        };
        let nested_parent = nested_entry_path
            .as_ref()
            .parent()
            .map(VfsPathRef::to_owned_path)
            .unwrap_or_else(VfsPath::root);
        let nested_siblings: Arc<dyn SiblingResolver> = Arc::new(NestedSiblingResolver {
            outer_toc: Arc::clone(&cur_toc),
            outer_key: cur_meta.key,
            outer_transform_hash: base_th,
            outer_plan: cur_plan_ref.clone(),
            outer_size: cur_size,
            outer_siblings: cur_siblings.clone(),
            parent_dir: nested_parent,
            case_insensitive: ci,
            scope_tag: node.scope_tag,
            content_tag: cur_policy.content_tag,
        });
        let next_siblings = Some(nested_siblings);

        let (next_size, next_toc) = load_toc_for_blob(
            node,
            ctx,
            &nested_policy,
            &next_meta,
            &next_plan,
            next_siblings.clone(),
            rec.format_hint,
        )
        .await?;
        cur_meta = next_meta;
        cur_plan = Some(next_plan);
        cur_size = next_size;
        cur_toc = next_toc;
        cur_siblings = next_siblings;
        cur_virtual_path = nested_virtual;
        cur_policy = nested_policy;
        rem = nested_rem;
    }

    Ok(ResolvedArchive {
        archive_virtual_path: cur_virtual_path,
        archive_meta: cur_meta,
        archive_plan: cur_plan,
        archive_size: cur_size,
        toc: cur_toc,
        siblings: cur_siblings,
        inner_path: rem,
        policy: cur_policy,
    })
}

#[allow(clippy::too_many_arguments)]
async fn find_nested_split(
    node: &UnpackNode,
    ctx: &IoCtx,
    outer_virtual_path: &VfsPath,
    outer_recursive: bool,
    toc: &Arc<dyn ArchiveToc>,
    archive_plan: &mut Option<BlobPlan>,
    archive_size: u64,
    siblings: Option<&Arc<dyn SiblingResolver>>,
    rem: VfsPathRef<'_>,
    case_insensitive: bool,
) -> VfsResult<Option<(ArchiveEntryMeta, VfsPath, VfsPath, UnpackPolicy)>> {
    let mut prefix = VfsPath::root();
    let mut virtual_prefix = outer_virtual_path.clone();
    let mut iter = rem.segments();
    while let Some(seg) = iter.next() {
        prefix = prefix.join_segment(seg)?;
        virtual_prefix = virtual_prefix.join_segment(seg)?;
        if let Some(rec) = toc.tree().get_entry(&prefix, case_insensitive) {
            let resolved = node.rules.resolve(virtual_prefix.as_ref());
            let policy = resolved.as_ref();
            if !policy.enabled || !policy.allows_nested_unpack(outer_recursive) {
                return Ok(None);
            }
            let matched = if rec
                .format_hint
                .is_some_and(|hint| policy.find_format_by_id(hint).is_some())
            {
                true
            } else {
                match policy.detect_mode {
                    DetectMode::Suffix => policy.matches_suffix(seg),
                    DetectMode::Magic => {
                        if rec.size == 0 {
                            false
                        } else {
                            if archive_plan.is_none() {
                                let (_, opened_plan) = node
                                    .upstream
                                    .open_read(ctx, outer_virtual_path.as_ref())
                                    .await?;
                                *archive_plan = Some(opened_plan);
                            }
                            let plan_ref = archive_plan
                                .as_ref()
                                .expect("archive_plan initialized above");
                            let entry_plan = Arc::clone(toc)
                                .open_entry_with_siblings(
                                    &rec,
                                    plan_ref.clone(),
                                    archive_size,
                                    siblings.cloned(),
                                    ctx,
                                )
                                .await?;
                            let hdr = probe_header(&entry_plan, ctx, Some(rec.size)).await?;
                            policy.matches_any_magic(&hdr)
                        }
                    }
                }
            };
            return if matched {
                Ok(Some((
                    rec,
                    join_remaining(iter)?,
                    virtual_prefix,
                    policy.clone(),
                )))
            } else {
                Ok(None)
            };
        }
    }
    Ok(None)
}

/// Finds the first real upstream archive Blob along `path`.
///
/// Crucially, if a path segment matches an archive suffix (e.g. a real directory named
/// `backup.zip/`), probing upstream sees `NodeKind::Tree` (`IsADirectory`) and advances past
/// that segment instead of hijacking the real directory as a corrupt archive.
async fn find_real_upstream_archive(
    node: &UnpackNode,
    ctx: &IoCtx,
    path: VfsPathRef<'_>,
    need_plan: bool,
) -> VfsResult<Option<MatchedUpstreamArchive>> {
    let mut prefix = VfsPath::root();
    let mut iter = path.segments().peekable();
    while let Some(seg) = iter.next() {
        prefix = prefix.join_segment(seg)?;
        let resolved = node.rules.resolve(prefix.as_ref());
        let policy = resolved.as_ref();
        if !policy.enabled {
            continue;
        }
        let has_remaining = iter.peek().is_some();
        match policy.detect_mode {
            DetectMode::Suffix => {
                if !policy.matches_suffix(seg) {
                    continue;
                }
                if need_plan && has_remaining {
                    match node.upstream.open_read(ctx, prefix.as_ref()).await {
                        Ok((meta, plan)) if meta.is_blob() => {
                            return Ok(Some(MatchedUpstreamArchive {
                                archive_path: prefix,
                                inner_path: join_remaining(iter)?,
                                policy: policy.clone(),
                                meta,
                                plan: Some(plan),
                            }));
                        }
                        Ok(_) => continue,
                        Err(e) if e.kind() == VfsErrorKind::IsADirectory => continue,
                        Err(e) => return Err(e),
                    }
                } else {
                    match node.upstream.lookup(ctx, prefix.as_ref()).await {
                        Ok(meta) if meta.is_blob() => {
                            return Ok(Some(MatchedUpstreamArchive {
                                archive_path: prefix,
                                inner_path: join_remaining(iter)?,
                                policy: policy.clone(),
                                meta,
                                plan: None,
                            }));
                        }
                        Ok(_) => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
            DetectMode::Magic => match node.upstream.lookup(ctx, prefix.as_ref()).await {
                Ok(meta) if meta.is_blob() => {
                    let (opened_meta, plan) = node.upstream.open_read(ctx, prefix.as_ref()).await?;
                    let hdr = probe_header(&plan, ctx, opened_meta.blob_size()).await?;
                    return if policy.matches_any_magic(&hdr) {
                        Ok(Some(MatchedUpstreamArchive {
                            archive_path: prefix,
                            inner_path: join_remaining(iter)?,
                            policy: policy.clone(),
                            meta: opened_meta,
                            plan: Some(plan),
                        }))
                    } else {
                        Ok(None)
                    };
                }
                Ok(_) => continue,
                Err(e) if e.kind() == VfsErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            },
        }
    }
    Ok(None)
}

async fn list_upstream_passthrough(
    node: &UnpackNode,
    ctx: &IoCtx,
    dir_path: VfsPathRef<'_>,
    limit: Option<usize>,
) -> VfsResult<Vec<NodeMeta>> {
    let owned = dir_path.to_owned_path();
    let mut v = node.upstream.list(ctx, dir_path, limit).await?;
    for m in &mut v {
        ctx.cancel.check()?;
        if m.is_blob()
            && let Ok(child_path) = owned.join_segment(&m.canonical_name)
        {
            let r = node.rules.resolve(child_path.as_ref());
            let p = r.as_ref();
            if p.enabled {
                let should_project = match p.detect_mode {
                    DetectMode::Suffix => p.matches_suffix(&m.canonical_name),
                    DetectMode::Magic => {
                        if let Ok((_, plan)) =
                            node.upstream.open_read(ctx, child_path.as_ref()).await
                            && let Ok(hdr) = probe_header(&plan, ctx, m.blob_size()).await
                        {
                            p.matches_any_magic(&hdr)
                        } else {
                            false
                        }
                    }
                };
                if should_project {
                    m.kind = NodeKind::Tree;
                    m.readonly_attr = true;
                }
            }
        }
        m.key = m.key.derive(node.scope_tag);
    }
    Ok(v)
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
        NodeKind::Blob(derive_entry_blob_meta(
            base_th,
            resolved.policy.content_tag,
            resolved.toc.sibling_deps_tag(),
            rec.size,
        ))
    };
    NodeMeta {
        key: derive_entry_key(resolved.archive_meta.key, node.scope_tag, rec.path.as_ref()),
        canonical_name: Arc::from(rec.path.as_ref().file_name().unwrap_or("")),
        kind,
        timestamps: rec.timestamps,
        readonly_attr: true,
        attrs: if project_as_nested_tree {
            None
        } else {
            rec.attrs.clone()
        },
    }
}

fn dir_node_meta(
    node: &UnpackNode,
    resolved: &ResolvedArchive,
    dir_path: VfsPathRef<'_>,
    name: Arc<str>,
) -> NodeMeta {
    NodeMeta {
        key: node.entry_key(resolved.archive_meta.key, dir_path),
        canonical_name: name,
        kind: NodeKind::Tree,
        timestamps: resolved.archive_meta.timestamps,
        readonly_attr: true,
        attrs: None,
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

        if !self.has_magic {
            let this = self.clone();
            let Some((archive_path, inner_path, _)) = self.split_first_suffix(path) else {
                return self
                    .upstream
                    .lookup(ctx, path)
                    .map(move |res| res.map(|m| this.derive_passthrough_meta(m)));
            };
            if inner_path.is_root() {
                return self
                    .upstream
                    .lookup(ctx, archive_path.as_ref())
                    .map(move |res| res.map(|m| this.project_archive_root_meta(m)));
            }
        }

        let (this, ctx, owned) = (self.clone(), ctx.clone(), path.to_owned_path());
        MaybeAsync::pending(async move {
            let Some(matched) =
                find_real_upstream_archive(&this, &ctx, owned.as_ref(), false).await?
            else {
                let m = this.upstream.lookup(&ctx, owned.as_ref()).await?;
                return Ok(this.derive_passthrough_meta(m));
            };
            if matched.inner_path.is_root() {
                return Ok(this.project_archive_root_meta(matched.meta));
            }
            let mut resolved = resolve_archive_chain(&this, &ctx, matched, true).await?;
            lookup_inside_resolved(&this, &ctx, &mut resolved).await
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

        if !self.has_magic && self.split_first_suffix(path).is_none() {
            let this = self.clone();
            let parent_owned = if self.rules.is_empty() {
                None
            } else {
                Some(path.to_owned_path())
            };
            return self.upstream.list(ctx, path, limit).map(move |res| {
                res.map(|mut v| {
                    for m in &mut v {
                        if m.is_blob() {
                            let should_project = if let Some(ref parent) = parent_owned {
                                parent.join_segment(&m.canonical_name).ok().is_some_and(|cp| {
                                    let r = this.rules.resolve(cp.as_ref());
                                    let p = r.as_ref();
                                    p.enabled && p.matches_suffix(&m.canonical_name)
                                })
                            } else {
                                let p = this.rules.base();
                                p.enabled && p.matches_suffix(&m.canonical_name)
                            };
                            if should_project {
                                m.kind = NodeKind::Tree;
                                m.readonly_attr = true;
                            }
                        }
                        m.key = m.key.derive(this.scope_tag);
                    }
                    v
                })
            });
        }

        let (this, ctx, owned) = (self.clone(), ctx.clone(), path.to_owned_path());
        MaybeAsync::pending(async move {
            let Some(matched) =
                find_real_upstream_archive(&this, &ctx, owned.as_ref(), false).await?
            else {
                return list_upstream_passthrough(&this, &ctx, owned.as_ref(), limit).await;
            };
            let mut resolved = resolve_archive_chain(&this, &ctx, matched, false).await?;
            list_inside_resolved(&this, &ctx, &mut resolved, limit).await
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

        if !self.has_magic {
            let this = self.clone();
            let Some((archive_path, inner_path, _)) = self.split_first_suffix(path) else {
                return self.upstream.open_read(ctx, path).map(move |res| {
                    res.map(|(m, plan)| (this.derive_passthrough_meta(m), plan))
                });
            };
            if inner_path.is_root() {
                // Verify the target actually exists so missing `.zip` paths return `NotFound`
                // rather than `IsADirectory`! Both existing real dirs and projected archives
                // then cleanly return `IsADirectory`.
                return self.upstream.lookup(ctx, archive_path.as_ref()).map(|res| match res {
                    Ok(_) => Err(VfsError::new(
                        VfsErrorKind::IsADirectory,
                        "archive root is projected as a directory",
                    )),
                    Err(e) => Err(e),
                });
            }
        }

        let (this, ctx, owned) = (self.clone(), ctx.clone(), path.to_owned_path());
        MaybeAsync::pending(async move {
            let Some(matched) =
                find_real_upstream_archive(&this, &ctx, owned.as_ref(), true).await?
            else {
                let (m, plan) = this.upstream.open_read(&ctx, owned.as_ref()).await?;
                return Ok((this.derive_passthrough_meta(m), plan));
            };
            if matched.inner_path.is_root() {
                return Err(VfsError::new(
                    VfsErrorKind::IsADirectory,
                    "archive root is projected as a directory",
                ));
            }
            let mut resolved = resolve_archive_chain(&this, &ctx, matched, false).await?;
            open_inside_resolved(&this, &ctx, &mut resolved).await
        })
    }

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        self.upstream
            .volume_space_hint(ctx)
            .map(|opt| opt.map(VolumeSpace::as_read_only))
    }
}

async fn is_nested_entry_archive(
    node: &UnpackNode,
    ctx: &IoCtx,
    resolved: &mut ResolvedArchive,
    rec: &ArchiveEntryMeta,
) -> bool {
    if !resolved.policy.recursive && !node.has_recursive_override {
        return false;
    }
    let Ok(entry_virtual) = join_vfs_paths(&resolved.archive_virtual_path, rec.path.as_ref())
    else {
        return false;
    };
    let r = node.rules.resolve(entry_virtual.as_ref());
    let policy = r.as_ref();
    if !policy.enabled || !policy.allows_nested_unpack(resolved.policy.recursive) {
        return false;
    }
    if rec
        .format_hint
        .is_some_and(|hint| policy.find_format_by_id(hint).is_some())
    {
        return true;
    }
    match policy.detect_mode {
        DetectMode::Suffix => rec
            .path
            .as_ref()
            .file_name()
            .is_some_and(|n| policy.matches_suffix(n)),
        DetectMode::Magic => {
            if rec.size == 0 {
                return false;
            }
            let Ok(archive_plan) = ensure_archive_plan(node, ctx, resolved).await else {
                return false;
            };
            let archive_plan = archive_plan.clone();
            let Ok(entry_plan) = Arc::clone(&resolved.toc)
                .open_entry_with_siblings(
                    rec,
                    archive_plan,
                    resolved.archive_size,
                    resolved.siblings.clone(),
                    ctx,
                )
                .await
            else {
                return false;
            };
            probe_header(&entry_plan, ctx, Some(rec.size))
                .await
                .is_ok_and(|hdr| policy.matches_any_magic(&hdr))
        }
    }
}

async fn lookup_inside_resolved(
    node: &UnpackNode,
    ctx: &IoCtx,
    resolved: &mut ResolvedArchive,
) -> VfsResult<NodeMeta> {
    let ci = node.is_case_insensitive();
    let toc = Arc::clone(&resolved.toc);
    let tree = toc.tree();
    if let Some(rec) = tree.get_entry(&resolved.inner_path, ci) {
        let as_tree = is_nested_entry_archive(node, ctx, resolved, &rec).await;
        return Ok(entry_meta_to_node_meta(node, resolved, &rec, as_tree));
    }
    if let Some(dir) = tree.get_dir(&resolved.inner_path, ci) {
        let canonical_dir = dir.canonical_path();
        let name: Arc<str> = Arc::from(canonical_dir.as_ref().file_name().unwrap_or(""));
        return Ok(dir_node_meta(node, resolved, canonical_dir.as_ref(), name));
    }
    Err(VfsError::not_found(format!(
        "entry not found in archive: {}",
        resolved.inner_path
    )))
}

async fn list_inside_resolved(
    node: &UnpackNode,
    ctx: &IoCtx,
    resolved: &mut ResolvedArchive,
    limit: Option<usize>,
) -> VfsResult<Vec<NodeMeta>> {
    let ci = node.is_case_insensitive();
    let toc = Arc::clone(&resolved.toc);
    let tree = toc.tree();
    let Some(dir) = tree.get_dir(&resolved.inner_path, ci) else {
        if tree.get_entry(&resolved.inner_path, ci).is_some() {
            return Err(VfsError::new(
                VfsErrorKind::NotADirectory,
                format!(
                    "archive entry is a file, not a directory: {}",
                    resolved.inner_path
                ),
            ));
        }
        return Err(VfsError::not_found(format!(
            "directory not found in archive: {}",
            resolved.inner_path
        )));
    };
    let canonical_dir = dir.canonical_path();
    let cap = limit.unwrap_or(usize::MAX);
    let mut out = Vec::with_capacity(dir.len().min(cap));
    for child in dir.children() {
        if out.len() >= cap {
            break;
        }
        ctx.cancel.check()?;
        match child {
            ArchiveDirChild::Dir { name } => {
                let child_p = canonical_dir.join_segment(name)?;
                out.push(dir_node_meta(node, resolved, child_p.as_ref(), Arc::from(name)));
            }
            ArchiveDirChild::File { file_idx } => {
                let rec = dir.file_meta(file_idx, &canonical_dir)?;
                let as_tree = is_nested_entry_archive(node, ctx, resolved, &rec).await;
                out.push(entry_meta_to_node_meta(node, resolved, &rec, as_tree));
            }
        }
    }
    Ok(out)
}

async fn open_inside_resolved(
    node: &UnpackNode,
    ctx: &IoCtx,
    resolved: &mut ResolvedArchive,
) -> VfsResult<(NodeMeta, BlobPlan)> {
    if resolved.inner_path.is_root() {
        return Err(VfsError::new(
            VfsErrorKind::IsADirectory,
            "nested archive root is projected as a directory",
        ));
    }
    let ci = node.is_case_insensitive();
    let toc = Arc::clone(&resolved.toc);
    let tree = toc.tree();
    let Some(rec) = tree.get_entry(&resolved.inner_path, ci) else {
        if tree.get_dir(&resolved.inner_path, ci).is_some() {
            return Err(VfsError::new(
                VfsErrorKind::IsADirectory,
                format!("archive path is a directory: {}", resolved.inner_path),
            ));
        }
        return Err(VfsError::not_found(format!(
            "entry not found in archive: {}",
            resolved.inner_path
        )));
    };
    if is_nested_entry_archive(node, ctx, resolved, &rec).await {
        return Err(VfsError::new(
            VfsErrorKind::IsADirectory,
            "nested archive is projected as a directory",
        ));
    }

    let archive_plan = ensure_archive_plan(node, ctx, resolved).await?.clone();
    let meta = entry_meta_to_node_meta(node, resolved, &rec, false);
    let plan = Arc::clone(&resolved.toc)
        .open_entry_with_siblings(
            &rec,
            archive_plan,
            resolved.archive_size,
            resolved.siblings.clone(),
            ctx,
        )
        .await?;
    Ok((meta, plan))
}
