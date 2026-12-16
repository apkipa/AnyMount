//! Fused in-place archive unpacker (`UnpackNode`) supporting pluggable formats, lazy directory
//! projection, magic-first detection, and arbitrary-order recursive archive nesting.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anymount_core::{
    BlobExecutor, BlobMeta, BlobPlan, Capabilities, CaseSemantics, FsNode, IoCtx, MaybeAsync,
    Mutability, NodeKey, NodeKind, NodeMeta, VfsError, VfsErrorKind, VfsPath, VfsPathRef,
    VfsResult, VolumeSpace,
};
use path_charset::{CharsetPolicy, CrossEntropyDetector};

use crate::{DEFAULT_DECODE_MEMORY_LIMIT, DEFAULT_SOLID_ORDER_GRACE_MS};
use crate::cache::{ArchivePool, TocCacheKey, ends_with_suffix};
use crate::format::{
    ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveRegistry, ArchiveToc, SiblingBlob,
    SiblingResolver, validate_sibling_name,
};
use crate::tree::{ArchiveEntryMeta, DetectMode, DuplicateEntryPolicy};

const MAGIC_PROBE_BYTES: usize = 32;
const MAX_NESTED_DEPTH: usize = 16;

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
    /// Content-affecting tag (formats + duplicate policy + encoding + password) mixed into
    /// `BlobMeta::transform_hash` so runtime tuning knobs never invalidate downstream caches/ETags.
    content_tag: u64,
    /// Full TOC pool cache tag (includes `memory_limit_bytes` and `solid_order_grace`).
    toc_cache_tag: u64,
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
        let parse_opts = ArchiveParseOpts {
            duplicate_policy: DuplicateEntryPolicy::LastWins,
            encoding: CharsetPolicy::Auto,
            detector: CrossEntropyDetector::arc(),
            password: None,
            memory_limit_bytes: DEFAULT_DECODE_MEMORY_LIMIT,
            solid_order_grace: Duration::from_millis(DEFAULT_SOLID_ORDER_GRACE_MS),
            decode_pool,
        };
        let formats: Arc<[Arc<dyn ArchiveFormat>]> = Arc::from(formats);
        let (content_tag, toc_cache_tag) = compute_node_tags(&formats, &parse_opts);
        Self {
            upstream,
            formats,
            format_default_suffixes: Arc::from(default_sufs),
            suffixes: Arc::from(union_sufs),
            match_case: false,
            recursive: true,
            detect_mode: DetectMode::Suffix,
            parse_opts,
            content_tag,
            toc_cache_tag,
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

    pub fn with_suffixes<I, S>(mut self, suffixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<Arc<str>>,
    {
        self.suffixes = Arc::from(suffixes.into_iter().map(Into::into).collect::<Vec<_>>());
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

    fn refresh_tags(&mut self) {
        let (content_tag, toc_cache_tag) = compute_node_tags(&self.formats, &self.parse_opts);
        self.content_tag = content_tag;
        self.toc_cache_tag = toc_cache_tag;
    }

    pub fn with_duplicate_policy(mut self, policy: DuplicateEntryPolicy) -> Self {
        self.parse_opts.duplicate_policy = policy;
        self.refresh_tags();
        self
    }

    pub fn with_encoding(mut self, encoding: CharsetPolicy) -> Self {
        self.parse_opts.encoding = encoding;
        self.refresh_tags();
        self
    }

    pub fn with_password(mut self, password: Option<impl Into<Arc<str>>>) -> Self {
        self.parse_opts.password = password.map(Into::into).filter(|s| !s.is_empty());
        self.refresh_tags();
        self
    }

    pub fn with_memory_limit_bytes(mut self, bytes: u64) -> Self {
        self.parse_opts.memory_limit_bytes = bytes.max(1024 * 1024);
        self.refresh_tags();
        self
    }

    pub fn with_solid_order_grace(mut self, grace: Duration) -> Self {
        self.parse_opts.solid_order_grace = grace;
        self.refresh_tags();
        self
    }

    fn is_case_insensitive(&self) -> bool {
        self.upstream.capabilities().case_semantics == CaseSemantics::CaseInsensitive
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
                return Some((cur, join_remaining(iter).ok()?));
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
        }
        m.key = self.entry_key(m.key, VfsPathRef::ROOT);
        m
    }

    fn matches_any_magic(&self, header: &[u8]) -> bool {
        self.formats.iter().any(|f| f.matches_magic(header))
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
            .cloned()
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
            .map(|rec| self.entry_fingerprint(rec));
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
    archive_meta: NodeMeta,
    archive_plan: BlobPlan,
    archive_size: u64,
    toc: Arc<dyn ArchiveToc>,
    siblings: Option<Arc<dyn SiblingResolver>>,
    inner_path: VfsPath,
}

async fn load_toc_for_blob(
    node: &UnpackNode,
    ctx: &IoCtx,
    archive_meta: &NodeMeta,
    archive_plan: &BlobPlan,
    siblings: Option<Arc<dyn SiblingResolver>>,
) -> VfsResult<(u64, Arc<dyn ArchiveToc>)> {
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
        options_tag: node.toc_cache_tag,
    };
    if let Some(cached) = node.pool.get_toc(cache_key)
        && sibling_deps_valid(&cached, siblings.as_ref(), ctx).await?
    {
        return Ok((archive_size, cached));
    }

    let header = probe_header(archive_plan, ctx, Some(archive_size)).await?;
    let format = node
        .select_format(&archive_meta.canonical_name, &header)
        .ok_or_else(|| {
            VfsError::corrupt_archive(format!(
                "no registered archive format matched '{}'",
                archive_meta.canonical_name
            ))
        })?;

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
            &node.parse_opts,
            ctx,
        )
        .await?;
    node.pool.insert_toc(cache_key, Arc::clone(&toc));
    Ok((archive_size, toc))
}

/// Resolves an initial `(archive_path, inner_path)` and descends through any nested archives
/// when `node.recursive == true` (up to `MAX_NESTED_DEPTH`).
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
    let first_parent = first_archive
        .as_ref()
        .parent()
        .map(VfsPathRef::to_owned_path)
        .unwrap_or_else(VfsPath::root);
    let first_siblings: Arc<dyn SiblingResolver> = Arc::new(UpstreamSiblingResolver {
        upstream: Arc::clone(&node.upstream),
        parent_dir: first_parent,
    });
    let mut cur_siblings: Option<Arc<dyn SiblingResolver>> = Some(first_siblings);
    let (mut cur_size, mut cur_toc) =
        load_toc_for_blob(node, ctx, &cur_meta, &cur_plan, cur_siblings.clone()).await?;
    let mut rem = first_inner;

    if node.recursive {
        let ci = node.is_case_insensitive();
        let mut depth = 0usize;
        while !rem.is_root() {
            let next_split = match node.detect_mode {
                DetectMode::Suffix => node.split_first_suffix(rem.as_ref()).and_then(
                    |(cand, rest)| {
                        cur_toc
                            .tree()
                            .get_entry(&cand, ci)
                            .map(|rec| (rec.clone(), rest))
                    },
                ),
                DetectMode::Magic => {
                    find_magic_nested_split(
                        node,
                        ctx,
                        &cur_toc,
                        &cur_plan,
                        cur_size,
                        cur_siblings.as_ref(),
                        rem.as_ref(),
                        ci,
                    )
                    .await?
                }
            };

            let Some((rec, nested_rem)) = next_split else {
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

            let nested_entry_path = &rec.path;
            let next_plan = Arc::clone(&cur_toc)
                .open_entry_with_siblings(
                    &rec,
                    cur_plan.clone(),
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
                    node.content_tag,
                    cur_toc.sibling_deps_tag(),
                    rec.size,
                )),
                timestamps: rec.timestamps,
                readonly_attr: true,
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
                outer_plan: cur_plan.clone(),
                outer_size: cur_size,
                outer_siblings: cur_siblings.clone(),
                parent_dir: nested_parent,
                case_insensitive: ci,
                scope_tag: node.scope_tag,
                content_tag: node.content_tag,
            });
            let next_siblings = Some(nested_siblings);

            let (next_size, next_toc) =
                load_toc_for_blob(node, ctx, &next_meta, &next_plan, next_siblings.clone()).await?;
            cur_meta = next_meta;
            cur_plan = next_plan;
            cur_size = next_size;
            cur_toc = next_toc;
            cur_siblings = next_siblings;
            rem = nested_rem;
        }
    }

    Ok(ResolvedArchive {
        archive_meta: cur_meta,
        archive_plan: cur_plan,
        archive_size: cur_size,
        toc: cur_toc,
        siblings: cur_siblings,
        inner_path: rem,
    })
}

#[allow(clippy::too_many_arguments)]
async fn find_magic_nested_split(
    node: &UnpackNode,
    ctx: &IoCtx,
    toc: &Arc<dyn ArchiveToc>,
    archive_plan: &BlobPlan,
    archive_size: u64,
    siblings: Option<&Arc<dyn SiblingResolver>>,
    rem: VfsPathRef<'_>,
    case_insensitive: bool,
) -> VfsResult<Option<(ArchiveEntryMeta, VfsPath)>> {
    let mut prefix = VfsPath::root();
    let mut iter = rem.segments();
    while let Some(seg) = iter.next() {
        prefix = prefix.join_segment(seg)?;
        if let Some(rec) = toc.tree().get_entry(&prefix, case_insensitive) {
            let entry_plan = Arc::clone(toc)
                .open_entry_with_siblings(
                    rec,
                    archive_plan.clone(),
                    archive_size,
                    siblings.cloned(),
                    ctx,
                )
                .await?;
            let hdr = probe_header(&entry_plan, ctx, Some(rec.size)).await?;
            return if node.matches_any_magic(&hdr) {
                Ok(Some((rec.clone(), join_remaining(iter)?)))
            } else {
                Ok(None)
            };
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
                let hdr = probe_header(&plan, ctx, meta.blob_size()).await?;
                return if node.matches_any_magic(&hdr) {
                    Ok(Some((prefix, join_remaining(iter)?)))
                } else {
                    Ok(None)
                };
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
        NodeKind::Blob(derive_entry_blob_meta(
            base_th,
            node.content_tag,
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
            let this = self.clone();
            let Some((archive_path, inner_path)) = self.split_first_suffix(path) else {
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
            let ctx = ctx.clone();
            return MaybeAsync::pending(async move {
                let resolved =
                    resolve_archive_chain(&this, &ctx, archive_path, inner_path, true).await?;
                lookup_inside_resolved(&this, &ctx, &resolved).await
            });
        }

        let (this, ctx, owned) = (self.clone(), ctx.clone(), path.to_owned_path());
        MaybeAsync::pending(async move {
            let Some((archive_path, inner_path)) =
                find_magic_upstream_split(&this, &ctx, owned.as_ref()).await?
            else {
                let m = this.upstream.lookup(&ctx, owned.as_ref()).await?;
                return Ok(this.derive_passthrough_meta(m));
            };
            if inner_path.is_root() {
                let m = this.upstream.lookup(&ctx, archive_path.as_ref()).await?;
                return Ok(this.project_archive_root_meta(m));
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
            let this = self.clone();
            let Some((archive_path, inner_path)) = self.split_first_suffix(path) else {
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
            let ctx = ctx.clone();
            return MaybeAsync::pending(async move {
                let resolved =
                    resolve_archive_chain(&this, &ctx, archive_path, inner_path, false).await?;
                list_inside_resolved(&this, &ctx, &resolved, limit).await
            });
        }

        let (this, ctx, owned) = (self.clone(), ctx.clone(), path.to_owned_path());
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
                        && let Ok(hdr) = probe_header(&plan, &ctx, m.blob_size()).await
                        && this.matches_any_magic(&hdr)
                    {
                        m.kind = NodeKind::Tree;
                        m.readonly_attr = true;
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
            let this = self.clone();
            let Some((archive_path, inner_path)) = self.split_first_suffix(path) else {
                return self.upstream.open_read(ctx, path).map(move |res| {
                    res.map(|(m, plan)| (this.derive_passthrough_meta(m), plan))
                });
            };
            if inner_path.is_root() {
                return MaybeAsync::ready(Err(VfsError::new(
                    VfsErrorKind::IsADirectory,
                    "archive root is projected as a directory",
                )));
            }
            let ctx = ctx.clone();
            return MaybeAsync::pending(async move {
                let resolved =
                    resolve_archive_chain(&this, &ctx, archive_path, inner_path, false).await?;
                open_inside_resolved(&this, &ctx, &resolved).await
            });
        }

        let (this, ctx, owned) = (self.clone(), ctx.clone(), path.to_owned_path());
        MaybeAsync::pending(async move {
            let Some((archive_path, inner_path)) =
                find_magic_upstream_split(&this, &ctx, owned.as_ref()).await?
            else {
                let (m, plan) = this.upstream.open_read(&ctx, owned.as_ref()).await?;
                return Ok((this.derive_passthrough_meta(m), plan));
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

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        self.upstream
            .volume_space_hint(ctx)
            .map(|opt| opt.map(VolumeSpace::as_read_only))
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
                .open_entry_with_siblings(
                    rec,
                    resolved.archive_plan.clone(),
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
                .is_ok_and(|hdr| node.matches_any_magic(&hdr))
        }
    }
}

async fn lookup_inside_resolved(
    node: &UnpackNode,
    ctx: &IoCtx,
    resolved: &ResolvedArchive,
) -> VfsResult<NodeMeta> {
    let inner = &resolved.inner_path;
    let ci = node.is_case_insensitive();
    let tree = resolved.toc.tree();
    if let Some(rec) = tree.get_entry(inner, ci) {
        let as_tree = is_nested_entry_archive(node, ctx, resolved, rec).await;
        return Ok(entry_meta_to_node_meta(node, resolved, rec, as_tree));
    }
    if let Some((canonical_dir, _)) = tree.get_dir(inner, ci) {
        let name: Arc<str> = Arc::from(canonical_dir.as_ref().file_name().unwrap_or(""));
        return Ok(dir_node_meta(node, resolved, canonical_dir.as_ref(), name));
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
    let ci = node.is_case_insensitive();
    let tree = resolved.toc.tree();
    let Some((canonical_dir, children)) = tree.get_dir(inner, ci) else {
        if tree.get_entry(inner, ci).is_some() {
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
        let child_p = canonical_dir.join_segment(name)?;
        if is_dir {
            out.push(dir_node_meta(node, resolved, child_p.as_ref(), Arc::clone(name)));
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
    let ci = node.is_case_insensitive();
    let tree = resolved.toc.tree();
    let Some(rec) = tree.get_entry(inner, ci) else {
        if tree.get_dir(inner, ci).is_some() {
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
        .open_entry_with_siblings(
            rec,
            resolved.archive_plan.clone(),
            resolved.archive_size,
            resolved.siblings.clone(),
            ctx,
        )
        .await?;
    Ok((meta, plan))
}
