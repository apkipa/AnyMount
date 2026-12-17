//! `MuxMkvNode`: zero-copy virtual Matroska (`.mkv`) remux operator (`FsNode`).
//!
//! Follows the same depth-1 selector + cascading [`PathRuleSet`] model as `unpack` and `wasm`:
//! - `detect = "suffix"` (default): zero-I/O depth-1 filter matching candidate directory suffixes
//!   (default `[".usm"]`), so unrelated folders and lazy virtual archives are never eagerly opened.
//! - `detect = "content"`: inspects directory contents regardless of directory name (globally or
//!   scoped to specific subtrees via `[[nodes.<id>.rules]]`).

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anymount_core::{
    BlobFingerprint, BlobMeta, BlobPlan, Capabilities, CaseSemantics, FsNode, IoCtx, MaybeAsync,
    MergePolicy, Mutability, NodeKey, NodeKind, NodeMeta, PathRule, PathRuleSet, Timestamp,
    Timestamps, VfsError, VfsPath, VfsPathRef, VfsResult, VolumeSpace,
};
use moka::sync::Cache;

use crate::mkv_builder::{
    AudioTrackInput, MkvIndex, VideoInputKind, VideoTrackInput, build_mkv_index, parse_fps_str,
};

const DOMAIN_MKV_NODE_KEY: u64 = 0x4D55_584D_4B56_3031; // "MUXMKV01"
const DOMAIN_MKV_OPTS: u64 = 0x4D4B_564F_5054_5331; // "MKVOPTS1"
const MAX_BUNDLE_ENTRIES: usize = 32;
const PROBE_CACHE_CAPACITY: u64 = 16_384;
const PROBE_CACHE_TTL: Duration = Duration::from_secs(5);
const DEFAULT_DIR_SUFFIXES: &[&str] = &[".usm"];

/// Controls how [`MuxMkvNode`] exposes virtual `.mkv` files relative to their source track directories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(rename_all = "snake_case"))]
pub enum MkvLayout {
    /// Collapse `<dir>/` (e.g. `ending.usm/`) into a single virtual file `ending.mkv`.
    #[default]
    Collapse,
    /// Expose `ending.mkv` alongside the original `<dir>/` directory in its parent.
    KeepTracks,
    /// Keep `<dir>/` as a directory and inject `ending.mkv` inside it alongside raw tracks.
    Inside,
}

/// Controls how [`MuxMkvNode`] selects candidate directories to inspect for remuxable A/V tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(rename_all = "snake_case"))]
pub enum MkvDetectMode {
    /// Fast depth-1 zero-I/O suffix filter: only inspect directories whose name ends with one of
    /// `suffixes` (default `[".usm"]`). Preserves upstream lazy archive projection.
    #[default]
    Suffix,
    /// Content-based detection: inspect directory contents (up to 32 entries) regardless of name.
    /// Recommended for narrow subtrees via `[[nodes.<id>.rules]]`.
    Content,
}

/// Effective per-path policy for [`MuxMkvNode`], resolved via [`PathRuleSet`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxMkvPolicy {
    pub enabled: bool,
    pub layout: MkvLayout,
    pub detect: MkvDetectMode,
    pub suffixes: Arc<[Arc<str>]>,
    pub match_case: bool,
}

impl Default for MuxMkvPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            layout: MkvLayout::Collapse,
            detect: MkvDetectMode::Suffix,
            suffixes: Arc::from(
                DEFAULT_DIR_SUFFIXES
                    .iter()
                    .map(|&s| Arc::<str>::from(s))
                    .collect::<Vec<_>>(),
            ),
            match_case: false,
        }
    }
}

impl MuxMkvPolicy {
    #[inline]
    fn matches_dir(&self, dir_name: &str) -> bool {
        if !self.enabled {
            return false;
        }
        match self.detect {
            MkvDetectMode::Content => true,
            MkvDetectMode::Suffix => self
                .suffixes
                .iter()
                .any(|s| ends_with_suffix(dir_name, s.as_ref(), self.match_case)),
        }
    }

    fn mkv_name_for_dir(&self, dir_name: &str, collision_with_real: bool) -> String {
        if dir_name.is_empty() {
            return "video.mkv".to_string();
        }
        if collision_with_real {
            return format!("{dir_name}.mkv");
        }
        for suf in self.suffixes.iter() {
            if !suf.is_empty()
                && dir_name.len() > suf.len()
                && ends_with_suffix(dir_name, suf.as_ref(), self.match_case)
            {
                let stem = &dir_name[..dir_name.len() - suf.len()];
                return format!("{stem}.mkv");
            }
        }
        format!("{dir_name}.mkv")
    }
}

/// Cascading per-path override patch for [`MuxMkvNode`].
#[derive(Debug, Clone, Default)]
pub struct MuxMkvPolicyPatch {
    pub enabled: Option<bool>,
    pub layout: Option<MkvLayout>,
    pub detect: Option<MkvDetectMode>,
    pub suffixes: Option<Arc<[Arc<str>]>>,
    pub match_case: Option<bool>,
}

impl MergePolicy for MuxMkvPolicy {
    type Patch = MuxMkvPolicyPatch;

    fn apply_patch(&mut self, patch: &Self::Patch) {
        if let Some(enabled) = patch.enabled {
            self.enabled = enabled;
        }
        if let Some(layout) = patch.layout {
            self.layout = layout;
        }
        if let Some(detect) = patch.detect {
            self.detect = detect;
        }
        if let Some(ref suffixes) = patch.suffixes {
            self.suffixes = Arc::clone(suffixes);
        }
        if let Some(match_case) = patch.match_case {
            self.match_case = match_case;
        }
    }
}

/// Configuration options for [`MuxMkvNode`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxMkvOptions {
    pub enabled: bool,
    pub layout: MkvLayout,
    pub detect: MkvDetectMode,
    pub suffixes: Vec<String>,
    pub match_case: bool,
    pub fallback_fps: (u32, u32),
    pub cue_interval_ms: u64,
}

impl Default for MuxMkvOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            layout: MkvLayout::Collapse,
            detect: MkvDetectMode::Suffix,
            suffixes: DEFAULT_DIR_SUFFIXES.iter().map(|s| (*s).to_string()).collect(),
            match_case: false,
            fallback_fps: (30_000, 1001),
            cue_interval_ms: 1000,
        }
    }
}

impl MuxMkvOptions {
    fn to_base_policy(&self) -> MuxMkvPolicy {
        MuxMkvPolicy {
            enabled: self.enabled,
            layout: self.layout,
            detect: self.detect,
            suffixes: Arc::from(
                self.suffixes
                    .iter()
                    .map(|s| Arc::<str>::from(s.as_str()))
                    .collect::<Vec<_>>(),
            ),
            match_case: self.match_case,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct IndexCacheKey {
    video_fp: BlobFingerprint,
    video_attrs_hash: u64,
    audio_fps: Vec<BlobFingerprint>,
    opts_hash: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct BundleProbeKey {
    dir_key: NodeKey,
    modified: Option<Timestamp>,
    changed: Option<Timestamp>,
}

#[derive(Clone)]
enum CachedBundleProbe {
    NotBundle,
    Bundle(Arc<DetectedBundle>),
}

/// Bounded cache of built [`MkvIndex`] structures and directory bundle-probe outcomes
/// managed via `StatefulRegistry` across hot reloads.
pub struct MkvIndexPool {
    cache: Cache<IndexCacheKey, MkvIndex>,
    probe_cache: Cache<BundleProbeKey, CachedBundleProbe>,
    hits: AtomicU64,
    misses: AtomicU64,
    max_entries: u64,
}

impl fmt::Debug for MkvIndexPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MkvIndexPool")
            .field("entries", &self.cache.entry_count())
            .field("probe_entries", &self.probe_cache.entry_count())
            .field("max_entries", &self.max_entries)
            .field("hits", &self.hits.load(Ordering::Relaxed))
            .field("misses", &self.misses.load(Ordering::Relaxed))
            .finish()
    }
}

impl MkvIndexPool {
    pub fn new(max_entries: u64) -> Arc<Self> {
        let cap = max_entries.clamp(1, 4096);
        Arc::new(Self {
            cache: Cache::builder().max_capacity(cap).build(),
            probe_cache: Cache::builder()
                .max_capacity(PROBE_CACHE_CAPACITY)
                .time_to_live(PROBE_CACHE_TTL)
                .build(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            max_entries: cap,
        })
    }

    pub fn entry_count(&self) -> u64 {
        self.cache.entry_count()
    }

    pub fn max_entries(&self) -> u64 {
        self.max_entries
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
}

/// Discovered upstream track bundle inside a single directory.
#[derive(Clone)]
struct DetectedBundle {
    video_name: Arc<str>,
    video_kind: VideoInputKind,
    video_meta: NodeMeta,
    audio_entries: Vec<(Arc<str>, NodeMeta)>,
    timestamps: Timestamps,
    dir_key: NodeKey,
}

#[inline]
fn ends_with_suffix(s: &str, suf: &str, match_case: bool) -> bool {
    if suf.is_empty() {
        return false;
    }
    if match_case {
        s.ends_with(suf)
    } else {
        let sb = s.as_bytes();
        let eb = suf.as_bytes();
        sb.len() >= eb.len() && sb[sb.len() - eb.len()..].eq_ignore_ascii_case(eb)
    }
}

#[inline]
fn is_companion_ext(name: &str) -> bool {
    const COMPANION_EXTS: &[&str] = &[
        ".adx", ".hca", ".m2v", ".bin", ".srt", ".ass", ".txt", ".json", ".hcakey",
    ];
    COMPANION_EXTS
        .iter()
        .any(|ext| ends_with_suffix(name, ext, false))
}

/// Returns true iff `name` has a track or companion extension permitted inside a `DetectedBundle`.
/// Any other file immediately disqualifies its parent directory from being a collapsed bundle.
#[inline]
fn is_bundle_member_name(name: &str) -> bool {
    ends_with_suffix(name, ".ivf", false)
        || ends_with_suffix(name, ".h264", false)
        || ends_with_suffix(name, ".264", false)
        || ends_with_suffix(name, ".wav", false)
        || is_companion_ext(name)
}

impl DetectedBundle {
    fn cache_key(&self, opts_hash: u64) -> Option<IndexCacheKey> {
        let video_fp = self.video_meta.blob_fingerprint()?;
        let mut audio_fps = Vec::with_capacity(self.audio_entries.len());
        for (_, m) in &self.audio_entries {
            audio_fps.push(m.blob_fingerprint()?);
        }
        Some(IndexCacheKey {
            video_fp,
            video_attrs_hash: self.video_meta.attrs_hash(),
            audio_fps,
            opts_hash,
        })
    }

    fn transform_hash(&self, opts_hash: u64) -> u64 {
        let mut k = NodeKey::ROOT_SEED
            .derive(DOMAIN_MKV_NODE_KEY)
            .derive(opts_hash)
            .derive(self.video_meta.key.as_u64())
            .derive(self.video_meta.blob_size().unwrap_or(0))
            .derive(
                self.video_meta
                    .blob_fingerprint()
                    .map(|f| f.transform_hash)
                    .unwrap_or(0),
            )
            .derive(self.video_meta.attrs_hash());
        for (_, m) in &self.audio_entries {
            k = k
                .derive(m.key.as_u64())
                .derive(m.blob_size().unwrap_or(0))
                .derive(m.blob_fingerprint().map(|f| f.transform_hash).unwrap_or(0));
        }
        k.as_u64()
    }
}

fn collect_all_suffixes(
    base: &MuxMkvPolicy,
    rules: &[PathRule<MuxMkvPolicyPatch>],
) -> Arc<[Arc<str>]> {
    let mut out: Vec<Arc<str>> = Vec::new();
    let mut push_unique = |s: &Arc<str>| {
        if !s.is_empty() && !out.iter().any(|e| e.eq_ignore_ascii_case(s)) {
            out.push(Arc::clone(s));
        }
    };
    for s in base.suffixes.iter() {
        push_unique(s);
    }
    for r in rules {
        if let Some(ref sufs) = r.patch.suffixes {
            for s in sufs.iter() {
                push_unique(s);
            }
        }
    }
    Arc::from(out)
}

/// Zero-copy virtual Matroska (`.mkv`) remux operator node.
#[derive(Clone)]
pub struct MuxMkvNode {
    upstream: Arc<dyn FsNode>,
    rules: PathRuleSet<MuxMkvPolicy>,
    all_suffixes: Arc<[Arc<str>]>,
    fallback_fps: (u32, u32),
    cue_interval_ms: u64,
    pool: Arc<MkvIndexPool>,
    scope_tag: u64,
}

impl fmt::Debug for MuxMkvNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MuxMkvNode")
            .field("rules", &self.rules)
            .field("fallback_fps", &self.fallback_fps)
            .field("cue_interval_ms", &self.cue_interval_ms)
            .field("pool", &self.pool)
            .finish()
    }
}

impl MuxMkvNode {
    pub fn new(
        upstream: Arc<dyn FsNode>,
        options: MuxMkvOptions,
        pool: Arc<MkvIndexPool>,
        scope_tag: u64,
    ) -> Self {
        let base = options.to_base_policy();
        let all_suffixes = Arc::clone(&base.suffixes);
        Self {
            upstream,
            rules: PathRuleSet::base_only(base),
            all_suffixes,
            fallback_fps: options.fallback_fps,
            cue_interval_ms: options.cue_interval_ms,
            pool,
            scope_tag,
        }
    }

    /// Attaches cascading per-path override rules inheriting upstream [`CaseSemantics`].
    pub fn with_rules(mut self, rules: Vec<PathRule<MuxMkvPolicyPatch>>) -> Result<Self, String> {
        let base = self.rules.base().clone();
        let semantics = self.upstream.capabilities().case_semantics;
        self.all_suffixes = collect_all_suffixes(&base, &rules);
        self.rules = PathRuleSet::compile_for_semantics(base, rules, semantics)?;
        Ok(self)
    }

    fn is_case_insensitive(&self) -> bool {
        self.upstream.capabilities().case_semantics == CaseSemantics::CaseInsensitive
    }

    fn eq_name(&self, a: &str, b: &str) -> bool {
        if self.is_case_insensitive() {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    }

    fn fold_name(&self, s: &str) -> String {
        if self.is_case_insensitive() {
            s.to_ascii_lowercase()
        } else {
            s.to_string()
        }
    }

    fn derive_passthrough(&self, mut meta: NodeMeta) -> NodeMeta {
        meta.key = meta.key.derive(self.scope_tag);
        meta
    }

    /// Stable hash of byte-affecting mux parameters only (`fallback_fps`, `cue_interval_ms`),
    /// so toggling `layout` / `detect` never invalidates `MkvIndexPool` or WebDAV ETags.
    #[inline]
    fn index_opts_hash(&self) -> u64 {
        NodeKey::ROOT_SEED
            .derive(DOMAIN_MKV_OPTS)
            .derive(u64::from(self.fallback_fps.0))
            .derive(u64::from(self.fallback_fps.1))
            .derive(self.cue_interval_ms)
            .as_u64()
    }

    fn cache_probe(&self, key: BundleProbeKey, bundle: Option<&Arc<DetectedBundle>>) {
        self.pool.probe_cache.insert(
            key,
            match bundle {
                Some(b) => CachedBundleProbe::Bundle(Arc::clone(b)),
                None => CachedBundleProbe::NotBundle,
            },
        );
    }

    fn derive_mkv_meta(
        &self,
        bundle: &DetectedBundle,
        mkv_name: Arc<str>,
        total_size: u64,
    ) -> NodeMeta {
        let th = bundle.transform_hash(self.index_opts_hash());
        NodeMeta {
            key: bundle.dir_key.derive(self.scope_tag).derive(DOMAIN_MKV_NODE_KEY),
            canonical_name: mkv_name,
            kind: NodeKind::Blob(BlobMeta {
                size: Some(total_size),
                transform_hash: th,
            }),
            timestamps: bundle.timestamps,
            readonly_attr: true,
            attrs: None,
        }
    }

    /// Classifies an already-fetched directory listing as a clean A/V track bundle (zero I/O).
    fn classify_bundle_entries(
        entries: &[NodeMeta],
        dir_key: NodeKey,
        timestamps: Timestamps,
    ) -> Option<Arc<DetectedBundle>> {
        if entries.is_empty() || entries.len() > MAX_BUNDLE_ENTRIES {
            return None;
        }
        let mut primary_video: Option<(Arc<str>, VideoInputKind, NodeMeta, bool)> = None;
        let mut video_count = 0usize;
        let mut audios: Vec<(Arc<str>, NodeMeta)> = Vec::new();

        for m in entries {
            if !m.is_blob() {
                // Any subdirectory disqualifies this folder from being treated as a flat track bundle.
                return None;
            }
            let name = m.canonical_name.as_ref();
            let vid_kind = if ends_with_suffix(name, ".ivf", false) {
                Some(VideoInputKind::Ivf)
            } else if ends_with_suffix(name, ".h264", false)
                || ends_with_suffix(name, ".264", false)
            {
                Some(VideoInputKind::H264AnnexB)
            } else {
                None
            };
            if let Some(kind) = vid_kind {
                let is_alpha = name.len() >= 5 && name[..5].eq_ignore_ascii_case("alpha");
                if !is_alpha {
                    video_count += 1;
                    let is_preferred = name.eq_ignore_ascii_case("video.ivf")
                        || name.eq_ignore_ascii_case("video.h264");
                    let replace = match &primary_video {
                        None => true,
                        Some((_, _, _, prev_pref)) => is_preferred && !*prev_pref,
                    };
                    if replace {
                        primary_video = Some((
                            Arc::clone(&m.canonical_name),
                            kind,
                            m.clone(),
                            is_preferred,
                        ));
                    }
                }
                continue;
            }
            if ends_with_suffix(name, ".wav", false) {
                audios.push((Arc::clone(&m.canonical_name), m.clone()));
                continue;
            }
            // Allow benign companion sidecar/unconverted tracks inside a track folder
            // (e.g. `.adx`, `.hca`, `.m2v`, `.bin`, `.srt`, `.ass`, `.txt`, `.json`),
            // while rejecting unrelated user folders containing arbitrary documents/executables.
            if !is_companion_ext(name) {
                return None;
            }
        }

        let (video_name, video_kind, video_meta, _) = primary_video?;
        if video_count > 4 {
            return None;
        }
        audios.sort_by(|a, b| a.0.cmp(&b.0));

        Some(Arc::new(DetectedBundle {
            video_name,
            video_kind,
            video_meta,
            audio_entries: audios,
            timestamps,
            dir_key,
        }))
    }

    /// Inspects an upstream directory to determine whether it is a clean remuxable A/V track bundle.
    async fn detect_bundle(
        &self,
        ctx: &IoCtx,
        dir_path: VfsPathRef<'_>,
        dir_meta: Option<&NodeMeta>,
    ) -> VfsResult<Option<Arc<DetectedBundle>>> {
        let probe_key = dir_meta.map(|dm| BundleProbeKey {
            dir_key: dm.key,
            modified: dm.timestamps.modified,
            changed: dm.timestamps.changed,
        });
        if let Some(pk) = probe_key
            && let Some(cached) = self.pool.probe_cache.get(&pk)
        {
            return Ok(match cached {
                CachedBundleProbe::NotBundle => None,
                CachedBundleProbe::Bundle(b) => Some(b),
            });
        }

        let entries = match self
            .upstream
            .list(ctx, dir_path, Some(MAX_BUNDLE_ENTRIES + 1))
            .await
        {
            Ok(v) => v,
            Err(e) if e.kind() == anymount_core::VfsErrorKind::Cancelled => return Err(e),
            Err(_) => {
                if let Some(pk) = probe_key {
                    self.cache_probe(pk, None);
                }
                return Ok(None);
            }
        };

        let (dir_key, timestamps) = match dir_meta {
            Some(dm) => (dm.key, dm.timestamps),
            None => match self.upstream.lookup(ctx, dir_path).await {
                Ok(dm) => (dm.key, dm.timestamps),
                Err(_) => match entries.first() {
                    Some(first) => (first.key, first.timestamps),
                    None => (NodeKey::ROOT_SEED, Timestamps::default()),
                },
            },
        };

        let bundle = Self::classify_bundle_entries(&entries, dir_key, timestamps);
        if let Some(pk) = probe_key {
            self.cache_probe(pk, bundle.as_ref());
        }
        Ok(bundle)
    }

    /// Builds or retrieves the cached [`MkvIndex`] for `bundle` (and opens upstream `BlobPlan`s
    /// when `need_plans` is true or on cache miss).
    async fn resolve_index(
        &self,
        ctx: &IoCtx,
        dir_path: VfsPathRef<'_>,
        bundle: &DetectedBundle,
        need_plans: bool,
    ) -> VfsResult<(MkvIndex, Option<Vec<BlobPlan>>)> {
        let cache_key = bundle.cache_key(self.index_opts_hash());

        if let Some(ref ck) = cache_key
            && let Some(cached) = self.pool.cache.get(ck)
        {
            self.pool.hits.fetch_add(1, Ordering::Relaxed);
            if !need_plans {
                return Ok((cached, None));
            }
            let plans = self.open_bundle_plans(ctx, dir_path, bundle).await?;
            return Ok((cached, Some(plans)));
        }

        self.pool.misses.fetch_add(1, Ordering::Relaxed);
        let plans = self.open_bundle_plans(ctx, dir_path, bundle).await?;

        let attr_width = bundle
            .video_meta
            .attr("video.width")
            .and_then(|s| s.parse::<u32>().ok());
        let attr_height = bundle
            .video_meta
            .attr("video.height")
            .and_then(|s| s.parse::<u32>().ok());
        let attr_fps = bundle
            .video_meta
            .attr("video.fps")
            .and_then(|s| parse_fps_str(s).ok());

        let video_in = VideoTrackInput {
            kind: bundle.video_kind,
            plan: plans[0].clone(),
            size: bundle.video_meta.blob_size().unwrap_or(0),
            attr_width,
            attr_height,
            attr_fps,
        };
        let audio_ins: Vec<AudioTrackInput> = bundle
            .audio_entries
            .iter()
            .enumerate()
            .map(|(i, (_, m))| AudioTrackInput {
                plan: plans[i + 1].clone(),
                size: m.blob_size().unwrap_or(0),
            })
            .collect();

        let fallback_fps = self.fallback_fps;
        let cue_interval_ms = self.cue_interval_ms;
        let ctx_clone = ctx.clone();

        let index = blocking::unblock(move || {
            build_mkv_index(&video_in, &audio_ins, fallback_fps, cue_interval_ms, &ctx_clone)
        })
        .await?;

        if let Some(ck) = cache_key {
            self.pool.cache.insert(ck, index.clone());
        }

        Ok((index, if need_plans { Some(plans) } else { None }))
    }

    async fn open_bundle_plans(
        &self,
        ctx: &IoCtx,
        dir_path: VfsPathRef<'_>,
        bundle: &DetectedBundle,
    ) -> VfsResult<Vec<BlobPlan>> {
        let dir_owned = dir_path.to_owned_path();
        let mut plans = Vec::with_capacity(1 + bundle.audio_entries.len());
        let vid_path = dir_owned.join_segment(&bundle.video_name)?;
        let (_, vid_plan) = self.upstream.open_read(ctx, vid_path.as_ref()).await?;
        plans.push(vid_plan);
        for (name, _) in &bundle.audio_entries {
            let apath = dir_owned.join_segment(name)?;
            let (_, aplan) = self.upstream.open_read(ctx, apath.as_ref()).await?;
            plans.push(aplan);
        }
        Ok(plans)
    }

    /// Checks whether the immediate parent directory of an existing upstream blob `path` is a
    /// collapsed bundle directory.
    ///
    /// Why checking ONLY the immediate parent (and ONLY for track/companion blobs whose parent
    /// matches `policy`) is exact: `classify_bundle_entries` rejects any directory containing
    /// subdirectories or non-track files, so neither grandparents nor parents of non-track files
    /// can ever be a collapsed bundle.
    async fn is_parent_collapsed_bundle(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        meta: &NodeMeta,
    ) -> VfsResult<bool> {
        if !meta.is_blob() || !is_bundle_member_name(&meta.canonical_name) {
            return Ok(false);
        }
        let Some(parent) = path.parent() else {
            return Ok(false);
        };
        if parent.is_root() {
            return Ok(false);
        }
        let parent_name = parent.file_name().unwrap_or("");
        let resolved = self.rules.resolve(parent);
        let ppol = resolved.as_ref();
        if !ppol.enabled || ppol.layout != MkvLayout::Collapse || !ppol.matches_dir(parent_name) {
            return Ok(false);
        }
        let Ok(pmeta) = self.upstream.lookup(ctx, parent).await else {
            return Ok(false);
        };
        if !pmeta.is_dir() {
            return Ok(false);
        }
        Ok(self.detect_bundle(ctx, parent, Some(&pmeta)).await?.is_some())
    }

    /// Attempts to resolve a virtual `.mkv` request (which did NOT directly exist in upstream).
    async fn resolve_virtual_mkv(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        need_plan: bool,
    ) -> VfsResult<Option<(NodeMeta, Option<BlobPlan>)>> {
        let Some(req_name) = path.file_name() else {
            return Ok(None);
        };
        if !ends_with_suffix(req_name, ".mkv", false) {
            return Ok(None);
        }
        let parent = path
            .parent()
            .map(VfsPathRef::to_owned_path)
            .unwrap_or_else(VfsPath::root);

        // 1. Check `Inside` layout on parent directory (or root-level bundle `/video.mkv`)
        let parent_resolved = self.rules.resolve(parent.as_ref());
        let parent_pol = parent_resolved.as_ref();
        if parent_pol.enabled {
            let parent_name = parent.as_ref().file_name().unwrap_or("");
            let allow_inside = (parent_pol.layout == MkvLayout::Inside
                && (parent.as_ref().is_root() || parent_pol.matches_dir(parent_name)))
                || (parent.as_ref().is_root() && self.eq_name(req_name, "video.mkv"));
            if allow_inside {
                let expected = parent_pol.mkv_name_for_dir(parent_name, false);
                if self.eq_name(req_name, &expected)
                    && let Ok(dir_meta) = self.upstream.lookup(ctx, parent.as_ref()).await
                    && dir_meta.is_dir()
                    && let Some(bundle) = self
                        .detect_bundle(ctx, parent.as_ref(), Some(&dir_meta))
                        .await?
                {
                    let (index, plans_opt) = self
                        .resolve_index(ctx, parent.as_ref(), &bundle, need_plan)
                        .await?;
                    let meta =
                        self.derive_mkv_meta(&bundle, Arc::from(expected), index.total_size);
                    let plan = plans_opt.map(|p| index.to_blob_plan(p));
                    return Ok(Some((meta, plan)));
                }
            }
        }

        // 2. Check `Collapse` / `KeepTracks` sibling candidate directories (`<stem><suf>`, `<stem>`)
        let stem = &req_name[..req_name.len() - 4]; // strip ".mkv"
        if stem.is_empty() {
            return Ok(None);
        }

        let mut candidates = Vec::with_capacity(self.all_suffixes.len() + 1);
        for suf in self.all_suffixes.iter() {
            candidates.push(format!("{stem}{suf}"));
        }
        candidates.push(stem.to_string());

        for cand_name in candidates {
            let Ok(cand_path) = parent.join_segment(&cand_name) else {
                continue;
            };
            let cand_resolved = self.rules.resolve(cand_path.as_ref());
            let cand_pol = cand_resolved.as_ref();
            if !cand_pol.enabled
                || cand_pol.layout == MkvLayout::Inside
                || !cand_pol.matches_dir(&cand_name)
            {
                continue;
            }
            let Ok(dir_meta) = self.upstream.lookup(ctx, cand_path.as_ref()).await else {
                continue;
            };
            if let Some(found) = self
                .try_resolve_bundle_candidate(
                    ctx,
                    &parent,
                    cand_path.as_ref(),
                    &dir_meta,
                    cand_pol,
                    req_name,
                    need_plan,
                )
                .await?
            {
                return Ok(Some(found));
            }
        }

        // Mixed-case suffix fallback on CaseSensitive upstreams when `!match_case`
        // (e.g. `opening.USM` listed as `opening.mkv` must still resolve on `lookup`/`open_read`).
        let any_ci_suffix = !self.rules.base().match_case
            || self.rules.any_rule(|p| p.match_case == Some(false));
        if !self.is_case_insensitive()
            && any_ci_suffix
            && let Ok(entries) = self.upstream.list(ctx, parent.as_ref(), None).await
        {
            for dir_meta in entries {
                if !dir_meta.is_dir() {
                    continue;
                }
                let cname = dir_meta.canonical_name.as_ref();
                let matches_stem_suffix = self.all_suffixes.iter().any(|suf| {
                    cname.len() == stem.len() + suf.len()
                        && cname.starts_with(stem)
                        && ends_with_suffix(cname, suf, false)
                });
                if !matches_stem_suffix {
                    continue;
                }
                let Ok(cand_path) = parent.join_segment(cname) else {
                    continue;
                };
                let cand_resolved = self.rules.resolve(cand_path.as_ref());
                let cand_pol = cand_resolved.as_ref();
                if !cand_pol.enabled || cand_pol.layout == MkvLayout::Inside {
                    continue;
                }
                if let Some(found) = self
                    .try_resolve_bundle_candidate(
                        ctx,
                        &parent,
                        cand_path.as_ref(),
                        &dir_meta,
                        cand_pol,
                        req_name,
                        need_plan,
                    )
                    .await?
                {
                    return Ok(Some(found));
                }
            }
        }

        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_resolve_bundle_candidate(
        &self,
        ctx: &IoCtx,
        parent: &VfsPath,
        cand_path: VfsPathRef<'_>,
        dir_meta: &NodeMeta,
        cand_pol: &MuxMkvPolicy,
        req_name: &str,
        need_plan: bool,
    ) -> VfsResult<Option<(NodeMeta, Option<BlobPlan>)>> {
        if !dir_meta.is_dir() || !cand_pol.matches_dir(&dir_meta.canonical_name) {
            return Ok(None);
        }
        let Some(bundle) = self
            .detect_bundle(ctx, cand_path, Some(dir_meta))
            .await?
        else {
            return Ok(None);
        };
        let primary_name = cand_pol.mkv_name_for_dir(&dir_meta.canonical_name, false);
        let fallback_name = cand_pol.mkv_name_for_dir(&dir_meta.canonical_name, true);
        let chosen_name = if self.eq_name(req_name, &primary_name) {
            primary_name
        } else if self.eq_name(req_name, &fallback_name) {
            // Only valid as fallback if `primary_name` collides with a real upstream entry
            let collides = match parent.join_segment(&primary_name) {
                Ok(p) => self.upstream.lookup(ctx, p.as_ref()).await.is_ok(),
                Err(_) => false,
            };
            if !collides {
                return Ok(None);
            }
            fallback_name
        } else {
            return Ok(None);
        };

        let (index, plans_opt) = self
            .resolve_index(ctx, cand_path, &bundle, need_plan)
            .await?;
        let meta = self.derive_mkv_meta(&bundle, Arc::from(chosen_name), index.total_size);
        let plan = plans_opt.map(|p| index.to_blob_plan(p));
        Ok(Some((meta, plan)))
    }

    async fn lookup_inner(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> VfsResult<NodeMeta> {
        ctx.cancel.check()?;
        if path.is_root() {
            return Ok(self.derive_passthrough(self.upstream.lookup(ctx, path).await?));
        }
        match self.upstream.lookup(ctx, path).await {
            Ok(meta) => {
                if meta.is_dir() {
                    let resolved = self.rules.resolve(path);
                    let pol = resolved.as_ref();
                    if pol.enabled
                        && pol.layout == MkvLayout::Collapse
                        && pol.matches_dir(&meta.canonical_name)
                        && self.detect_bundle(ctx, path, Some(&meta)).await?.is_some()
                    {
                        return Err(VfsError::not_found(format!(
                            "directory '{}' is collapsed into a virtual .mkv file",
                            path.as_str()
                        )));
                    }
                } else if self.is_parent_collapsed_bundle(ctx, path, &meta).await? {
                    return Err(VfsError::not_found(format!(
                        "path '{}' is collapsed into a virtual .mkv file",
                        path.as_str()
                    )));
                }
                Ok(self.derive_passthrough(meta))
            }
            Err(e) if e.kind() == anymount_core::VfsErrorKind::NotFound => {
                if let Some((vmeta, _)) = self.resolve_virtual_mkv(ctx, path, false).await? {
                    return Ok(vmeta);
                }
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    async fn list_inner(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> VfsResult<Vec<NodeMeta>> {
        ctx.cancel.check()?;
        // Single upstream.list() call, reused for both self-bundle classification and child projection.
        let entries = self.upstream.list(ctx, path, None).await?;

        let self_resolved = self.rules.resolve(path);
        let self_pol = self_resolved.as_ref();
        let self_name = path.file_name().unwrap_or("");
        let check_self_collapse = !path.is_root()
            && self_pol.enabled
            && self_pol.layout == MkvLayout::Collapse
            && self_pol.matches_dir(self_name);
        let inject_inside = self_pol.enabled
            && ((self_pol.layout == MkvLayout::Inside
                && (path.is_root() || self_pol.matches_dir(self_name)))
                || path.is_root());

        let self_bundle = if (check_self_collapse || inject_inside)
            && entries.len() <= MAX_BUNDLE_ENTRIES
            && entries.iter().all(NodeMeta::is_blob)
            && let Ok(dir_meta) = self.upstream.lookup(ctx, path).await
            && dir_meta.is_dir()
        {
            let b = Self::classify_bundle_entries(&entries, dir_meta.key, dir_meta.timestamps);
            self.cache_probe(
                BundleProbeKey {
                    dir_key: dir_meta.key,
                    modified: dir_meta.timestamps.modified,
                    changed: dir_meta.timestamps.changed,
                },
                b.as_ref(),
            );
            b
        } else {
            None
        };

        if check_self_collapse && self_bundle.is_some() {
            return Err(VfsError::not_found(format!(
                "directory '{}' is collapsed into a virtual .mkv file",
                path.as_str()
            )));
        }

        let existing_folded: HashSet<String> = entries
            .iter()
            .map(|m| self.fold_name(&m.canonical_name))
            .collect();

        let mut out = Vec::with_capacity(entries.len() + 1);

        // `Inside` layout (or root-level bundle): inject `<dir>.mkv` inside this dir
        if inject_inside && let Some(bundle) = self_bundle {
            let mkv_name = self_pol.mkv_name_for_dir(self_name, false);
            if !existing_folded.contains(&self.fold_name(&mkv_name))
                && let Ok((index, _)) = self.resolve_index(ctx, path, &bundle, false).await
            {
                out.push(self.derive_mkv_meta(&bundle, Arc::from(mkv_name), index.total_size));
            }
        }

        let dir_owned = path.to_owned_path();
        for m in entries {
            ctx.cancel.check()?;
            if m.is_dir()
                && let Ok(child_path) = dir_owned.join_segment(&m.canonical_name)
            {
                let child_resolved = self.rules.resolve(child_path.as_ref());
                let child_pol = child_resolved.as_ref();
                if child_pol.enabled
                    && child_pol.layout != MkvLayout::Inside
                    && child_pol.matches_dir(&m.canonical_name)
                    && let Some(bundle) = self
                        .detect_bundle(ctx, child_path.as_ref(), Some(&m))
                        .await?
                {
                    let primary = child_pol.mkv_name_for_dir(&m.canonical_name, false);
                    let collision = existing_folded.contains(&self.fold_name(&primary));
                    let mkv_name = if collision {
                        child_pol.mkv_name_for_dir(&m.canonical_name, true)
                    } else {
                        primary
                    };
                    match self
                        .resolve_index(ctx, child_path.as_ref(), &bundle, false)
                        .await
                    {
                        Ok((index, _)) => {
                            out.push(self.derive_mkv_meta(
                                &bundle,
                                Arc::from(mkv_name),
                                index.total_size,
                            ));
                            if child_pol.layout == MkvLayout::KeepTracks {
                                out.push(self.derive_passthrough(m));
                            }
                            continue;
                        }
                        Err(e) if e.kind() == anymount_core::VfsErrorKind::Cancelled => {
                            return Err(e);
                        }
                        Err(_) => {
                            // Failed to parse malformed track -> fall back to passthrough dir
                        }
                    }
                }
            }
            out.push(self.derive_passthrough(m));
        }

        if let Some(lim) = limit {
            out.truncate(lim);
        }
        Ok(out)
    }

    async fn open_read_inner(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> VfsResult<(NodeMeta, BlobPlan)> {
        ctx.cancel.check()?;
        match self.upstream.open_read(ctx, path).await {
            Ok((meta, plan)) => {
                if self.is_parent_collapsed_bundle(ctx, path, &meta).await? {
                    return Err(VfsError::not_found(format!(
                        "path '{}' is collapsed into a virtual .mkv file",
                        path.as_str()
                    )));
                }
                Ok((self.derive_passthrough(meta), plan))
            }
            Err(e) if e.kind() == anymount_core::VfsErrorKind::NotFound => {
                if let Some((vmeta, Some(plan))) = self.resolve_virtual_mkv(ctx, path, true).await?
                {
                    return Ok((vmeta, plan));
                }
                Err(e)
            }
            Err(e) if e.kind() == anymount_core::VfsErrorKind::IsADirectory => {
                if !path.is_root() {
                    let resolved = self.rules.resolve(path);
                    let pol = resolved.as_ref();
                    let name = path.file_name().unwrap_or("");
                    if pol.enabled
                        && pol.layout == MkvLayout::Collapse
                        && pol.matches_dir(name)
                        && self.detect_bundle(ctx, path, None).await?.is_some()
                    {
                        return Err(VfsError::not_found(format!(
                            "directory '{}' is collapsed into a virtual .mkv file",
                            path.as_str()
                        )));
                    }
                }
                Err(e)
            }
            Err(e) => Err(e),
        }
    }
}

impl FsNode for MuxMkvNode {
    fn capabilities(&self) -> Capabilities {
        let up = self.upstream.capabilities();
        Capabilities {
            mutability: Mutability::ReadOnly,
            case_semantics: up.case_semantics,
        }
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        let this = self.clone();
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        MaybeAsync::pending(async move { this.lookup_inner(&ctx, path.as_ref()).await })
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        let this = self.clone();
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        MaybeAsync::pending(async move { this.list_inner(&ctx, path.as_ref(), limit).await })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        let this = self.clone();
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        MaybeAsync::pending(async move { this.open_read_inner(&ctx, path.as_ref()).await })
    }

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        self.upstream
            .volume_space_hint(ctx)
            .map(|opt| opt.map(VolumeSpace::as_read_only))
    }
}
