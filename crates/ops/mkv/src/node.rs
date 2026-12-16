//! `MuxMkvNode`: zero-copy virtual Matroska (`.mkv`) remux operator (`FsNode`).

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anymount_core::{
    BlobFingerprint, BlobMeta, BlobPlan, Capabilities, CaseSemantics, FsNode, IoCtx, MaybeAsync,
    Mutability, NodeKey, NodeKind, NodeMeta, Timestamp, Timestamps, VfsError, VfsPath, VfsPathRef,
    VfsResult,
};
use moka::sync::Cache;

use crate::mkv_builder::{
    AudioTrackInput, MkvIndex, VideoInputKind, VideoTrackInput, build_mkv_index, parse_fps_str,
    validate_err,
};

const DOMAIN_MKV_NODE_KEY: u64 = 0x4D55_584D_4B56_3031; // "MUXMKV01"
const DOMAIN_MKV_OPTS: u64 = 0x4D4B_564F_5054_5331; // "MKVOPTS1"
const MAX_BUNDLE_ENTRIES: usize = 32;
const MAX_CONCURRENT_LIST_PROBES: usize = 8;
const PROBE_CACHE_CAPACITY: u64 = 16_384;
const PROBE_CACHE_TTL: Duration = Duration::from_secs(5);
const STRIPPABLE_DIR_SUFFIXES: &[&str] = &[".usm", ".cpk", ".pak"];
const SKIP_NON_VIDEO_DIR_SUFFIXES: &[&str] = &[
    ".bundle", ".unity3d", ".assets", ".acb", ".awb", ".zip", ".7z", ".rar", ".tar", ".gz", ".bz2",
    ".xz",
];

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

impl MkvLayout {
    pub const fn as_u64(self) -> u64 {
        match self {
            Self::Collapse => 1,
            Self::KeepTracks => 2,
            Self::Inside => 3,
        }
    }
}

/// Configuration options for [`MuxMkvNode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxMkvOptions {
    pub layout: MkvLayout,
    pub fallback_fps: (u32, u32),
    pub cue_interval_ms: u64,
}

impl Default for MuxMkvOptions {
    fn default() -> Self {
        Self {
            layout: MkvLayout::Collapse,
            fallback_fps: (30_000, 1001),
            cue_interval_ms: 1000,
        }
    }
}

impl MuxMkvOptions {
    fn hash_tag(&self) -> u64 {
        NodeKey::ROOT_SEED
            .derive(DOMAIN_MKV_OPTS)
            .derive(self.layout.as_u64())
            .derive(u64::from(self.fallback_fps.0))
            .derive(u64::from(self.fallback_fps.1))
            .derive(self.cue_interval_ms)
            .as_u64()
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
fn ends_with_ignore_ascii_case(s: &str, suf: &str) -> bool {
    let sb = s.as_bytes();
    let eb = suf.as_bytes();
    sb.len() >= eb.len() && sb[sb.len() - eb.len()..].eq_ignore_ascii_case(eb)
}

/// Fast O(1) zero-I/O pre-filter deciding whether an upstream directory can plausibly be a
/// remuxable A/V track bundle.
///
/// Skipping non-video virtual archive projections (`unityfs`, `unity_assets`, `cri_acb`,
/// `cri_afs2`, `zip`, `7z`, `rar`, ...) preserves `UnpackNode`'s lazy zero-I/O directory
/// projection so listing folders with hundreds of `.bundle`/`.acb`/`.zip` files never triggers
/// eager archive decompression or TOC parsing.
#[inline]
fn can_dir_be_bundle(meta: &NodeMeta) -> bool {
    if !meta.is_dir() {
        return false;
    }
    if let Some(proj) = meta.attr("archive.projected") {
        return proj == "cri_usm" || proj == "*";
    }
    !SKIP_NON_VIDEO_DIR_SUFFIXES
        .iter()
        .any(|suf| ends_with_ignore_ascii_case(&meta.canonical_name, suf))
}

/// Returns true iff `name` has a track or companion extension permitted inside a `DetectedBundle`.
/// Any other file immediately disqualifies its parent directory from being a collapsed bundle.
#[inline]
fn is_bundle_member_name(name: &str) -> bool {
    const MEMBER_EXTS: &[&str] = &[
        ".ivf", ".h264", ".264", ".wav", ".adx", ".hca", ".m2v", ".bin", ".srt", ".ass", ".txt",
        ".json", ".hcakey",
    ];
    MEMBER_EXTS
        .iter()
        .any(|ext| ends_with_ignore_ascii_case(name, ext))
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

/// Zero-copy virtual Matroska (`.mkv`) remux operator node.
pub struct MuxMkvNode {
    upstream: Arc<dyn FsNode>,
    options: MuxMkvOptions,
    pool: Arc<MkvIndexPool>,
    scope_tag: u64,
}

impl fmt::Debug for MuxMkvNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MuxMkvNode")
            .field("options", &self.options)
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
        Self {
            upstream,
            options,
            pool,
            scope_tag,
        }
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

    fn mkv_name_for_dir(dir_name: &str, collision_with_real: bool) -> String {
        if dir_name.is_empty() {
            return "video.mkv".to_string();
        }
        if collision_with_real {
            return format!("{dir_name}.mkv");
        }
        let lower = dir_name.to_ascii_lowercase();
        for suf in STRIPPABLE_DIR_SUFFIXES {
            if lower.ends_with(suf) && dir_name.len() > suf.len() {
                let stem = &dir_name[..dir_name.len() - suf.len()];
                return format!("{stem}.mkv");
            }
        }
        format!("{dir_name}.mkv")
    }

    fn derive_mkv_meta(
        &self,
        bundle: &DetectedBundle,
        mkv_name: Arc<str>,
        total_size: u64,
    ) -> NodeMeta {
        let th = bundle.transform_hash(self.options.hash_tag());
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
            let lower = m.canonical_name.to_ascii_lowercase();
            let vid_kind = if lower.ends_with(".ivf") {
                Some(VideoInputKind::Ivf)
            } else if lower.ends_with(".h264") || lower.ends_with(".264") {
                Some(VideoInputKind::H264AnnexB)
            } else {
                None
            };
            if let Some(kind) = vid_kind {
                let is_alpha = lower.starts_with("alpha");
                if !is_alpha {
                    video_count += 1;
                    let is_preferred = lower == "video.ivf" || lower == "video.h264";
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
            if lower.ends_with(".wav") {
                audios.push((Arc::clone(&m.canonical_name), m.clone()));
                continue;
            }
            // Allow benign companion sidecar/unconverted tracks inside an unpacked USM folder
            // (e.g. `.adx`, `.hca`, `.m2v`, `.bin`, `.srt`, `.ass`, `.txt`, `.json`),
            // while rejecting unrelated user folders containing arbitrary documents/executables.
            if !is_bundle_member_name(&m.canonical_name) {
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
        if let Some(dm) = dir_meta
            && !can_dir_be_bundle(dm)
        {
            return Ok(None);
        }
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
                    self.pool
                        .probe_cache
                        .insert(pk, CachedBundleProbe::NotBundle);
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
            self.pool.probe_cache.insert(
                pk,
                match &bundle {
                    Some(b) => CachedBundleProbe::Bundle(Arc::clone(b)),
                    None => CachedBundleProbe::NotBundle,
                },
            );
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
        let opts_hash = self.options.hash_tag();
        let cache_key = bundle.cache_key(opts_hash);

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

        let fallback_fps = self.options.fallback_fps;
        let cue_interval_ms = self.options.cue_interval_ms;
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
    /// Why checking ONLY the immediate parent (and ONLY for track/companion blobs) is exact:
    /// `detect_bundle` rejects any directory containing subdirectories or non-track files, so:
    /// - No proper ancestor of an existing directory can be a bundle (it contains a subdirectory);
    /// - No grandparent (or higher) of an existing file can be a bundle (it contains `parent`);
    /// - No parent of a non-track file (`.png`, `.bmp`, `.dll`, ...) can be a bundle.
    async fn is_parent_collapsed_bundle(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        meta: &NodeMeta,
    ) -> VfsResult<bool> {
        if self.options.layout != MkvLayout::Collapse
            || !meta.is_blob()
            || !is_bundle_member_name(&meta.canonical_name)
        {
            return Ok(false);
        }
        let Some(parent) = path.parent() else {
            return Ok(false);
        };
        if parent.is_root() {
            return Ok(false);
        }
        let Ok(pmeta) = self.upstream.lookup(ctx, parent).await else {
            return Ok(false);
        };
        if !can_dir_be_bundle(&pmeta) {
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
        if !req_name.to_ascii_lowercase().ends_with(".mkv") {
            return Ok(None);
        }
        let parent = path
            .parent()
            .map(VfsPathRef::to_owned_path)
            .unwrap_or_else(VfsPath::root);

        match self.options.layout {
            MkvLayout::Inside => {
                let parent_name = parent.as_ref().file_name().unwrap_or("");
                let expected = Self::mkv_name_for_dir(parent_name, false);
                if !self.eq_name(req_name, &expected) {
                    return Ok(None);
                }
                let Ok(dir_meta) = self.upstream.lookup(ctx, parent.as_ref()).await else {
                    return Ok(None);
                };
                if !dir_meta.is_dir() {
                    return Ok(None);
                }
                let Some(bundle) = self
                    .detect_bundle(ctx, parent.as_ref(), Some(&dir_meta))
                    .await?
                else {
                    return Ok(None);
                };
                let (index, plans_opt) = self
                    .resolve_index(ctx, parent.as_ref(), &bundle, need_plan)
                    .await?;
                let meta = self.derive_mkv_meta(&bundle, Arc::from(expected), index.total_size);
                let plan = plans_opt.map(|p| index.to_blob_plan(p));
                Ok(Some((meta, plan)))
            }
            MkvLayout::Collapse | MkvLayout::KeepTracks => {
                // Root-level bundle fallback (when root `/` itself is a track bundle -> `/video.mkv`)
                if parent.as_ref().is_root()
                    && self.eq_name(req_name, "video.mkv")
                    && let Ok(root_meta) = self.upstream.lookup(ctx, VfsPathRef::ROOT).await
                    && let Some(bundle) = self
                        .detect_bundle(ctx, VfsPathRef::ROOT, Some(&root_meta))
                        .await?
                {
                    let (index, plans_opt) = self
                        .resolve_index(ctx, VfsPathRef::ROOT, &bundle, need_plan)
                        .await?;
                    let meta =
                        self.derive_mkv_meta(&bundle, Arc::from("video.mkv"), index.total_size);
                    let plan = plans_opt.map(|p| index.to_blob_plan(p));
                    return Ok(Some((meta, plan)));
                }

                let stem = &req_name[..req_name.len() - 4]; // strip ".mkv"
                if stem.is_empty() {
                    return Ok(None);
                }

                // O(1) fast candidate checks: `<stem>.usm`, `<stem>`, `<stem>.cpk`, `<stem>.pak`, `<stem>.bundle`
                let mut candidates = Vec::with_capacity(5);
                candidates.push(format!("{stem}.usm"));
                candidates.push(stem.to_string());
                for suf in &STRIPPABLE_DIR_SUFFIXES[1..] {
                    candidates.push(format!("{stem}{suf}"));
                }

                for cand_name in candidates {
                    let Ok(cand_path) = parent.join_segment(&cand_name) else {
                        continue;
                    };
                    let Ok(dir_meta) = self.upstream.lookup(ctx, cand_path.as_ref()).await else {
                        continue;
                    };
                    if !dir_meta.is_dir() {
                        continue;
                    }
                    let Some(bundle) = self
                        .detect_bundle(ctx, cand_path.as_ref(), Some(&dir_meta))
                        .await?
                    else {
                        continue;
                    };
                    let primary_name = Self::mkv_name_for_dir(&dir_meta.canonical_name, false);
                    let fallback_name = Self::mkv_name_for_dir(&dir_meta.canonical_name, true);
                    let chosen_name = if self.eq_name(req_name, &primary_name) {
                        primary_name
                    } else if self.eq_name(req_name, &fallback_name) {
                        // Only valid as fallback if `primary_name` collides with a real upstream entry
                        let collides = parent
                            .join_segment(&primary_name)
                            .ok()
                            .is_some_and(|p| {
                                futures_lite::future::block_on(
                                    self.upstream.lookup(ctx, p.as_ref()),
                                )
                                .is_ok()
                            });
                        if !collides {
                            continue;
                        }
                        fallback_name
                    } else {
                        continue;
                    };

                    let (index, plans_opt) = self
                        .resolve_index(ctx, cand_path.as_ref(), &bundle, need_plan)
                        .await?;
                    let meta =
                        self.derive_mkv_meta(&bundle, Arc::from(chosen_name), index.total_size);
                    let plan = plans_opt.map(|p| index.to_blob_plan(p));
                    return Ok(Some((meta, plan)));
                }
                Ok(None)
            }
        }
    }

    async fn lookup_inner(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> VfsResult<NodeMeta> {
        ctx.cancel.check()?;
        if path.is_root() {
            return Ok(self.derive_passthrough(self.upstream.lookup(ctx, path).await?));
        }
        match self.upstream.lookup(ctx, path).await {
            Ok(meta) => {
                if self.options.layout == MkvLayout::Collapse {
                    if meta.is_dir() {
                        if can_dir_be_bundle(&meta)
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
        // Single upstream.list() call, reused for both self-bundle classification and child projection!
        let entries = self.upstream.list(ctx, path, None).await?;

        let check_self_collapse = !path.is_root() && self.options.layout == MkvLayout::Collapse;
        let inject_inside = self.options.layout == MkvLayout::Inside || path.is_root();
        let self_bundle = if (check_self_collapse || inject_inside)
            && entries.len() <= MAX_BUNDLE_ENTRIES
            && entries.iter().all(NodeMeta::is_blob)
            && let Ok(dir_meta) = self.upstream.lookup(ctx, path).await
            && can_dir_be_bundle(&dir_meta)
        {
            let b = Self::classify_bundle_entries(&entries, dir_meta.key, dir_meta.timestamps);
            self.pool.probe_cache.insert(
                BundleProbeKey {
                    dir_key: dir_meta.key,
                    modified: dir_meta.timestamps.modified,
                    changed: dir_meta.timestamps.changed,
                },
                match &b {
                    Some(bundle) => CachedBundleProbe::Bundle(Arc::clone(bundle)),
                    None => CachedBundleProbe::NotBundle,
                },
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

        // `Inside` layout (or root-level bundle in any layout): inject `<dir>.mkv` inside this dir
        if inject_inside && let Some(bundle) = self_bundle {
            let dir_name = path.file_name().unwrap_or("");
            let mkv_name = Self::mkv_name_for_dir(dir_name, false);
            if !existing_folded.contains(&self.fold_name(&mkv_name))
                && let Ok((index, _)) = self.resolve_index(ctx, path, &bundle, false).await
            {
                out.push(self.derive_mkv_meta(&bundle, Arc::from(mkv_name), index.total_size));
            }
        }

        let dir_owned = path.to_owned_path();
        if self.options.layout == MkvLayout::Inside {
            for m in entries {
                out.push(self.derive_passthrough(m));
            }
        } else {
            // Probe candidate child directories in bounded concurrent batches while passing
            // blobs and non-video projected archive dirs through with zero I/O.
            let mut probe_indices: Vec<usize> = Vec::new();
            for (idx, m) in entries.iter().enumerate() {
                if can_dir_be_bundle(m) {
                    probe_indices.push(idx);
                }
            }

            let mut resolved_mkvs: Vec<Option<NodeMeta>> = vec![None; entries.len()];
            for batch in probe_indices.chunks(MAX_CONCURRENT_LIST_PROBES) {
                ctx.cancel.check()?;
                let mut futs = Vec::with_capacity(batch.len());
                for &idx in batch {
                    let m = entries[idx].clone();
                    let dir_c = dir_owned.clone();
                    let existing_ref = &existing_folded;
                    futs.push(async move {
                        let Ok(child_path) = dir_c.join_segment(&m.canonical_name) else {
                            return Ok::<_, VfsError>((idx, None));
                        };
                        let Some(bundle) = self
                            .detect_bundle(ctx, child_path.as_ref(), Some(&m))
                            .await?
                        else {
                            return Ok((idx, None));
                        };
                        let primary = Self::mkv_name_for_dir(&m.canonical_name, false);
                        let collision = existing_ref.contains(&self.fold_name(&primary));
                        let mkv_name = if collision {
                            Self::mkv_name_for_dir(&m.canonical_name, true)
                        } else {
                            primary
                        };
                        match self
                            .resolve_index(ctx, child_path.as_ref(), &bundle, false)
                            .await
                        {
                            Ok((index, _)) => Ok((
                                idx,
                                Some(self.derive_mkv_meta(
                                    &bundle,
                                    Arc::from(mkv_name),
                                    index.total_size,
                                )),
                            )),
                            Err(e) if e.kind() == anymount_core::VfsErrorKind::Cancelled => Err(e),
                            Err(_) => Ok((idx, None)),
                        }
                    });
                }
                for (idx, mkv_opt) in join_batch(futs).await? {
                    resolved_mkvs[idx] = mkv_opt;
                }
            }

            for (m, mkv_opt) in entries.into_iter().zip(resolved_mkvs) {
                if let Some(mkv_meta) = mkv_opt {
                    out.push(mkv_meta);
                    if self.options.layout == MkvLayout::KeepTracks {
                        out.push(self.derive_passthrough(m));
                    }
                } else {
                    out.push(self.derive_passthrough(m));
                }
            }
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
                if let Some((vmeta, Some(plan))) = self.resolve_virtual_mkv(ctx, path, true).await? {
                    return Ok((vmeta, plan));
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
        let this = Arc::new(Self {
            upstream: Arc::clone(&self.upstream),
            options: self.options,
            pool: Arc::clone(&self.pool),
            scope_tag: self.scope_tag,
        });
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
        let this = Arc::new(Self {
            upstream: Arc::clone(&self.upstream),
            options: self.options,
            pool: Arc::clone(&self.pool),
            scope_tag: self.scope_tag,
        });
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        MaybeAsync::pending(async move { this.list_inner(&ctx, path.as_ref(), limit).await })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        let this = Arc::new(Self {
            upstream: Arc::clone(&self.upstream),
            options: self.options,
            pool: Arc::clone(&self.pool),
            scope_tag: self.scope_tag,
        });
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        MaybeAsync::pending(async move {
            this.open_read_inner(&ctx, path.as_ref())
                .await
                .map_err(|e| {
                    if e.kind() == anymount_core::VfsErrorKind::NotFound
                        || e.kind() == anymount_core::VfsErrorKind::Cancelled
                    {
                        e
                    } else {
                        validate_err(e.to_string())
                    }
                })
        })
    }
}

/// Polls a small batch of futures concurrently until all finish or the first error occurs.
async fn join_batch<F, T>(futs: Vec<F>) -> VfsResult<Vec<T>>
where
    F: std::future::Future<Output = VfsResult<T>>,
{
    let mut pinned: Vec<_> = futs.into_iter().map(Box::pin).collect();
    let mut results: Vec<Option<T>> = (0..pinned.len()).map(|_| None).collect();
    let mut remaining = pinned.len();

    std::future::poll_fn(|cx| {
        for (i, fut) in pinned.iter_mut().enumerate() {
            if results[i].is_some() {
                continue;
            }
            if let std::task::Poll::Ready(res) = fut.as_mut().poll(cx) {
                match res {
                    Ok(val) => {
                        results[i] = Some(val);
                        remaining -= 1;
                    }
                    Err(e) => return std::task::Poll::Ready(Err(e)),
                }
            }
        }
        if remaining == 0 {
            let out = std::mem::take(&mut results)
                .into_iter()
                .map(|o| o.expect("all batch futures completed"))
                .collect();
            std::task::Poll::Ready(Ok(out))
        } else {
            std::task::Poll::Pending
        }
    })
    .await
}
