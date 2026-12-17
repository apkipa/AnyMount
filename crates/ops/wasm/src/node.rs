//! `WasmNode` (`FsNode`): L2 virtual `File -> File` transcoding operator with:
//! - Cascading per-path [`PathRuleSet`] (`enabled`, `plugin`, `input_exts`, `output_ext`, `params`);
//! - O(1) invertible extension mapping (`Replace` / `Append`) with deterministic collision fallback;
//! - Optional `keep_original` mode to expose original and transcoded files side-by-side;
//! - Bounded `moka` [`WasmProbePool`] caching probe metadata & negative results with sibling invalidation;
//! - Bounded concurrent `list()` probing and affinity-pooled random-access [`WasmBlobReader`].

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anymount_core::{
    BlobFingerprint, BlobMeta, BlobPlan, BlobReader, Bytes, Capabilities, CaseSemantics, FsNode,
    IoCtx, LogicalRange, MaybeAsync, MergePolicy, Mutability, NodeAttrs, NodeKey, NodeKind,
    NodeMeta, PathRule, PathRuleSet, ReadIntoOut, VfsError, VfsErrorKind, VfsPath, VfsPathRef,
    VfsResult, VolumeSpace,
};
use moka::sync::Cache;

use crate::runtime::{
    ProbeOutcome, ProbeOutput, WasmModule, WasmSiblingDep, parent_dir_of, sibling_deps_valid,
};

const DEFAULT_PROBE_CACHE_ENTRIES: u64 = 16_384;
const MAX_CONCURRENT_LIST_PROBES: usize = 8;
const DOMAIN_WASM_NODE_KEY: u64 = 0x5741_534D_4B45_5921; // "WASMKEY!"
const DOMAIN_WASM_POLICY: u64 = 0x5741_534D_504F_4C21; // "WASMPOL!"
const DOMAIN_WASM_COOKIE: u64 = 0x5741_534D_434F_4F4B; // "WASMCOOK"

/// How virtual output filenames are derived from matched upstream filenames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(rename_all = "snake_case"))]
pub enum OutputNaming {
    /// Replace matched input extension with `output_ext` (e.g. `BGM.hca` -> `BGM.wav`).
    /// If a real upstream `BGM.wav` already exists, transparently falls back to `BGM.hca.wav`.
    #[default]
    Replace,
    /// Always append `output_ext` (e.g. `BGM.hca` -> `BGM.hca.wav`).
    Append,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ProbeCacheKey {
    fingerprint: BlobFingerprint,
    attrs_hash: u64,
    plugin_hash: u64,
    policy_hash: u64,
}

#[derive(Debug, Clone)]
enum ProbeCacheEntry {
    Accepted(ProbeOutput),
    Declined(Arc<[WasmSiblingDep]>),
}

impl ProbeCacheEntry {
    fn sibling_deps(&self) -> &[WasmSiblingDep] {
        match self {
            Self::Accepted(p) => &p.sibling_deps,
            Self::Declined(d) => d,
        }
    }
}

/// Shared bounded `moka` cache for WASM probe outcomes + live runtime metrics.
pub struct WasmProbePool {
    cache: Cache<ProbeCacheKey, ProbeCacheEntry>,
    probe_hits: AtomicU64,
    probe_misses: AtomicU64,
    read_calls: AtomicU64,
}

impl fmt::Debug for WasmProbePool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmProbePool")
            .field("entries", &self.cache.entry_count())
            .finish()
    }
}

impl Default for WasmProbePool {
    fn default() -> Self {
        Self {
            cache: Cache::builder()
                .max_capacity(DEFAULT_PROBE_CACHE_ENTRIES)
                .build(),
            probe_hits: AtomicU64::new(0),
            probe_misses: AtomicU64::new(0),
            read_calls: AtomicU64::new(0),
        }
    }
}

impl WasmProbePool {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn entry_count(&self) -> u64 {
        self.cache.run_pending_tasks();
        self.cache.entry_count()
    }

    pub fn probe_hits(&self) -> u64 {
        self.probe_hits.load(Ordering::Relaxed)
    }

    pub fn probe_misses(&self) -> u64 {
        self.probe_misses.load(Ordering::Relaxed)
    }

    pub fn read_calls(&self) -> u64 {
        self.read_calls.load(Ordering::Relaxed)
    }
}

fn is_secret_param_key(k: &str) -> bool {
    let low = k.to_ascii_lowercase();
    low.contains("key") || low.contains("pass") || low.contains("secret") || low.contains("token")
}

fn redacted_params_debug(params: &BTreeMap<String, String>) -> BTreeMap<&str, &str> {
    params
        .iter()
        .map(|(k, v)| {
            let shown = if is_secret_param_key(k) {
                "<redacted>"
            } else {
                v.as_str()
            };
            (k.as_str(), shown)
        })
        .collect()
}

fn ends_with_ext(name: &str, ext: &str, match_case: bool) -> bool {
    if ext.is_empty() {
        return false;
    }
    if match_case {
        name.ends_with(ext)
    } else {
        let nb = name.as_bytes();
        let eb = ext.as_bytes();
        nb.len() >= eb.len() && nb[nb.len() - eb.len()..].eq_ignore_ascii_case(eb)
    }
}

fn compute_wasm_policy_hash(
    plugin: Option<&Arc<WasmModule>>,
    output_ext: &str,
    params: &BTreeMap<String, String>,
) -> u64 {
    let mut key = NodeKey::ROOT_SEED.derive(DOMAIN_WASM_POLICY);
    if let Some(m) = plugin {
        key = key.derive(m.plugin_hash());
    }
    key = key.derive_bytes(output_ext.as_bytes());
    for (k, v) in params {
        key = key
            .derive(k.len() as u64)
            .derive_bytes(k.as_bytes())
            .derive(v.len() as u64)
            .derive_bytes(v.as_bytes());
    }
    key.as_u64()
}

/// Effective per-path WASM transcoding policy resolved via [`PathRuleSet`].
#[derive(Clone)]
pub struct WasmPolicy {
    pub enabled: bool,
    pub plugin: Option<Arc<WasmModule>>,
    pub input_exts: Arc<[Arc<str>]>,
    pub output_ext: Arc<str>,
    pub params: BTreeMap<String, String>,
    pub policy_hash: u64,
}

impl fmt::Debug for WasmPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmPolicy")
            .field("enabled", &self.enabled)
            .field(
                "plugin",
                &self.plugin.as_ref().map(|p| p.descriptor().id.as_str()),
            )
            .field("input_exts", &self.input_exts)
            .field("output_ext", &self.output_ext)
            .field("params", &redacted_params_debug(&self.params))
            .finish()
    }
}

impl WasmPolicy {
    pub fn new(
        enabled: bool,
        plugin: Option<Arc<WasmModule>>,
        input_exts_override: Option<Vec<String>>,
        output_ext_override: Option<String>,
        params: BTreeMap<String, String>,
    ) -> Self {
        let input_exts: Arc<[Arc<str>]> = match input_exts_override {
            Some(v) => Arc::from(v.into_iter().map(Arc::<str>::from).collect::<Vec<_>>()),
            None => match &plugin {
                Some(m) => Arc::from(
                    m.descriptor()
                        .input_exts
                        .iter()
                        .map(|s| Arc::<str>::from(s.as_str()))
                        .collect::<Vec<_>>(),
                ),
                None => Arc::from([]),
            },
        };
        let output_ext: Arc<str> = match output_ext_override {
            Some(s) => Arc::from(s),
            None => match &plugin {
                Some(m) => Arc::from(m.descriptor().output_ext.as_str()),
                None => Arc::from(""),
            },
        };
        let policy_hash = compute_wasm_policy_hash(plugin.as_ref(), &output_ext, &params);
        Self {
            enabled,
            plugin,
            input_exts,
            output_ext,
            params,
            policy_hash,
        }
    }

    fn matched_input_ext(&self, file_name: &str, match_case: bool) -> Option<&str> {
        self.input_exts
            .iter()
            .find(|ext| ends_with_ext(file_name, ext.as_ref(), match_case))
            .map(AsRef::as_ref)
    }
}

/// Cascading per-path override patch for [`WasmNode`].
#[derive(Clone, Default)]
pub struct WasmPolicyPatch {
    pub enabled: Option<bool>,
    pub plugin: Option<Arc<WasmModule>>,
    pub input_exts: Option<Arc<[Arc<str>]>>,
    pub output_ext: Option<Arc<str>>,
    /// Merged key-by-key on top of inherited `params` (empty string removes a key? No, overwrites).
    pub params: BTreeMap<String, String>,
}

impl fmt::Debug for WasmPolicyPatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmPolicyPatch")
            .field("enabled", &self.enabled)
            .field(
                "plugin",
                &self.plugin.as_ref().map(|p| p.descriptor().id.as_str()),
            )
            .field("input_exts", &self.input_exts)
            .field("output_ext", &self.output_ext)
            .field("params", &redacted_params_debug(&self.params))
            .finish()
    }
}

impl MergePolicy for WasmPolicy {
    type Patch = WasmPolicyPatch;

    fn apply_patch(&mut self, patch: &Self::Patch) {
        if let Some(e) = patch.enabled {
            self.enabled = e;
        }
        if let Some(ref m) = patch.plugin {
            self.plugin = Some(Arc::clone(m));
            if patch.input_exts.is_none() {
                self.input_exts = Arc::from(
                    m.descriptor()
                        .input_exts
                        .iter()
                        .map(|s| Arc::<str>::from(s.as_str()))
                        .collect::<Vec<_>>(),
                );
            }
            if patch.output_ext.is_none() {
                self.output_ext = Arc::from(m.descriptor().output_ext.as_str());
            }
            if patch.enabled.is_none() {
                self.enabled = true;
            }
        }
        if let Some(ref exts) = patch.input_exts {
            self.input_exts = Arc::clone(exts);
        }
        if let Some(ref out_ext) = patch.output_ext {
            self.output_ext = Arc::clone(out_ext);
        }
        for (k, v) in &patch.params {
            self.params.insert(k.clone(), v.clone());
        }
        self.policy_hash =
            compute_wasm_policy_hash(self.plugin.as_ref(), &self.output_ext, &self.params);
    }
}

/// Pair `(input_ext, output_ext)` collected across base + all rules for O(1) reverse `lookup()`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExtMapping {
    input_ext: Arc<str>,
    output_ext: Arc<str>,
}

/// L2 sandboxed WASM `File -> File` virtual transcoding operator (`type = "wasm"`).
#[derive(Clone)]
pub struct WasmNode {
    upstream: Arc<dyn FsNode>,
    rules: PathRuleSet<WasmPolicy>,
    ext_mappings: Arc<[ExtMapping]>,
    naming: OutputNaming,
    keep_original: bool,
    match_case: bool,
    pool: Arc<WasmProbePool>,
    scope_tag: u64,
}

impl fmt::Debug for WasmNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmNode")
            .field("rules", &self.rules)
            .field("naming", &self.naming)
            .field("keep_original", &self.keep_original)
            .finish()
    }
}

fn collect_ext_mappings(base: &WasmPolicy, rules: &[PathRule<WasmPolicyPatch>]) -> Arc<[ExtMapping]> {
    let mut out: Vec<ExtMapping> = Vec::new();
    let mut push_pair = |in_ext: &str, out_ext: &str| {
        if in_ext.is_empty() || out_ext.is_empty() {
            return;
        }
        if !out.iter().any(|m| {
            m.input_ext.eq_ignore_ascii_case(in_ext) && m.output_ext.eq_ignore_ascii_case(out_ext)
        }) {
            out.push(ExtMapping {
                input_ext: Arc::from(in_ext),
                output_ext: Arc::from(out_ext),
            });
        }
    };
    for ie in base.input_exts.iter() {
        push_pair(ie, &base.output_ext);
    }
    for r in rules {
        let mut eff = base.clone();
        eff.apply_patch(&r.patch);
        for ie in eff.input_exts.iter() {
            push_pair(ie, &eff.output_ext);
        }
    }
    Arc::from(out)
}

/// Non-policy behavior options for [`WasmNode`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WasmNodeOptions {
    pub naming: OutputNaming,
    pub keep_original: bool,
    pub match_case: bool,
}

impl WasmNode {
    pub fn try_new(
        upstream: Arc<dyn FsNode>,
        base: WasmPolicy,
        rules: Vec<PathRule<WasmPolicyPatch>>,
        options: WasmNodeOptions,
        pool: Arc<WasmProbePool>,
        scope_tag: u64,
    ) -> Result<Self, String> {
        let ext_mappings = collect_ext_mappings(&base, &rules);
        let semantics = upstream.capabilities().case_semantics;
        let compiled = PathRuleSet::compile_for_semantics(base, rules, semantics)?;
        Ok(Self {
            upstream,
            rules: compiled,
            ext_mappings,
            naming: options.naming,
            keep_original: options.keep_original,
            match_case: options.match_case,
            pool,
            scope_tag,
        })
    }

    fn is_case_insensitive(&self) -> bool {
        self.upstream.capabilities().case_semantics == CaseSemantics::CaseInsensitive
    }

    fn fold_name(&self, name: &str) -> String {
        if self.is_case_insensitive() {
            name.to_lowercase()
        } else {
            name.to_string()
        }
    }

    fn derive_passthrough_meta(&self, mut m: NodeMeta) -> NodeMeta {
        m.key = m.key.derive(self.scope_tag);
        m
    }

    fn derive_virtual_meta(
        &self,
        src_meta: &NodeMeta,
        virtual_name: Arc<str>,
        plugin_hash: u64,
        policy_hash: u64,
        probe: &ProbeOutput,
    ) -> NodeMeta {
        let base_th = src_meta
            .blob_fingerprint()
            .map(|f| f.transform_hash)
            .unwrap_or(0);
        let mut bm = BlobMeta {
            size: Some(probe.out_size),
            transform_hash: base_th,
        }
        .with_transform_tag(plugin_hash)
        .with_transform_tag(policy_hash);
        let attrs_hash = src_meta.attrs_hash();
        if attrs_hash != 0 {
            bm = bm.with_transform_tag(attrs_hash);
        }
        if probe.probe_state_hash != 0 {
            bm = bm.with_transform_tag(probe.probe_state_hash);
        }
        if probe.sibling_deps_tag != 0 {
            bm = bm.with_transform_tag(probe.sibling_deps_tag);
        }
        NodeMeta {
            key: src_meta.key.derive(self.scope_tag).derive(DOMAIN_WASM_NODE_KEY),
            canonical_name: virtual_name,
            kind: NodeKind::Blob(bm),
            timestamps: src_meta.timestamps,
            readonly_attr: true,
            attrs: None,
        }
    }

    fn compute_replaced_name(orig: &str, matched_in_ext: &str, out_ext: &str) -> String {
        let stem = &orig[..orig.len() - matched_in_ext.len()];
        format!("{stem}{out_ext}")
    }

    fn compute_appended_name(orig: &str, out_ext: &str) -> String {
        format!("{orig}{out_ext}")
    }

    fn build_call_params(
        policy: &WasmPolicy,
        src_path: VfsPathRef<'_>,
        file_name: &str,
    ) -> BTreeMap<String, String> {
        let mut map = policy.params.clone();
        map.insert("file_name".to_string(), file_name.to_string());
        map.insert("rel_path".to_string(), format!("/{}", src_path.as_str()));
        map
    }

    fn source_cookie(fp: BlobFingerprint, attrs_hash: u64, plugin_hash: u64, policy_hash: u64) -> u64 {
        NodeKey::ROOT_SEED
            .derive(DOMAIN_WASM_COOKIE)
            .derive(fp.key.as_u64())
            .derive(fp.size.unwrap_or(0))
            .derive(fp.transform_hash)
            .derive(attrs_hash)
            .derive(plugin_hash)
            .derive(policy_hash)
            .as_u64()
    }

    /// Probes `src_path` (using `ProbeCache` + sibling dependency validation) and returns
    /// `Ok(Some((plugin, policy, probe_output, src_plan_opt)))` if transformed, or `Ok(None)` if
    /// declined / ineligible.
    async fn probe_source(
        &self,
        ctx: &IoCtx,
        src_path: VfsPathRef<'_>,
        src_meta: &NodeMeta,
        open_plan_if_needed: Option<BlobPlan>,
    ) -> VfsResult<Option<(Arc<WasmModule>, WasmPolicy, ProbeOutput, Option<BlobPlan>)>> {
        if !src_meta.is_blob() {
            return Ok(None);
        }
        let resolved = self.rules.resolve(src_path);
        let policy = resolved.as_ref();
        if !policy.enabled {
            return Ok(None);
        }
        let Some(plugin) = policy.plugin.as_ref() else {
            return Ok(None);
        };
        if policy
            .matched_input_ext(&src_meta.canonical_name, self.match_case)
            .is_none()
        {
            return Ok(None);
        }
        let Some(fp) = src_meta.blob_fingerprint() else {
            return Ok(None);
        };
        let Some(src_size) = src_meta.blob_size() else {
            return Ok(None);
        };

        let parent_dir = parent_dir_of(src_path);
        let attrs_hash = src_meta.attrs_hash();
        let cache_key = ProbeCacheKey {
            fingerprint: fp,
            attrs_hash,
            plugin_hash: plugin.plugin_hash(),
            policy_hash: policy.policy_hash,
        };

        if let Some(cached) = self.pool.cache.get(&cache_key)
            && sibling_deps_valid(&self.upstream, &parent_dir, cached.sibling_deps(), ctx).await?
        {
            self.pool.probe_hits.fetch_add(1, Ordering::Relaxed);
            return match cached {
                ProbeCacheEntry::Accepted(out) => Ok(Some((
                    Arc::clone(plugin),
                    policy.clone(),
                    out,
                    open_plan_if_needed,
                ))),
                ProbeCacheEntry::Declined(_) => Ok(None),
            };
        }
        self.pool.probe_misses.fetch_add(1, Ordering::Relaxed);

        let src_plan = match open_plan_if_needed {
            Some(p) => p,
            None => self.upstream.open_read(ctx, src_path).await?.1,
        };
        let plugin_arc = Arc::clone(plugin);
        let policy_owned = policy.clone();
        let call_params = Self::build_call_params(&policy_owned, src_path, &src_meta.canonical_name);
        let cookie = Self::source_cookie(
            fp,
            attrs_hash,
            plugin_arc.plugin_hash(),
            policy_owned.policy_hash,
        );
        let upstream_arc = Arc::clone(&self.upstream);
        let parent_clone = parent_dir.clone();
        let plan_for_probe = src_plan.clone();
        let attrs_for_probe = src_meta.attrs.clone();
        let ctx_clone = ctx.clone();

        let probe_res = blocking::unblock(move || {
            plugin_arc.probe_blocking(
                plan_for_probe,
                src_size,
                cookie,
                upstream_arc,
                parent_clone,
                call_params,
                attrs_for_probe,
                &ctx_clone,
            )
        })
        .await?;

        match probe_res {
            ProbeOutcome::Accepted(out) => {
                self.pool
                    .cache
                    .insert(cache_key, ProbeCacheEntry::Accepted(out.clone()));
                Ok(Some((
                    Arc::clone(plugin),
                    policy_owned,
                    out,
                    Some(src_plan),
                )))
            }
            ProbeOutcome::Declined(deps) => {
                self.pool
                    .cache
                    .insert(cache_key, ProbeCacheEntry::Declined(deps));
                Ok(None)
            }
        }
    }

    /// Resolves a requested virtual path `path` (which did NOT exist directly in upstream) back to
    /// its upstream source candidate in O(k) upstream lookups (zero directory scanning).
    async fn resolve_virtual_target(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        need_plan: bool,
    ) -> VfsResult<Option<(NodeMeta, Option<BlobPlan>)>> {
        let Some(req_name) = path.file_name() else {
            return Ok(None);
        };
        let parent = parent_dir_of(path);

        // Candidate 1: Append / collision-fallback naming (`foo.hca.wav` -> `foo.hca`).
        for m in self.ext_mappings.iter() {
            if !ends_with_ext(req_name, &m.output_ext, self.match_case) {
                continue;
            }
            let stripped = &req_name[..req_name.len() - m.output_ext.len()];
            if !ends_with_ext(stripped, &m.input_ext, self.match_case) {
                continue;
            }
            let Ok(cand_path) = parent.join_segment(stripped) else {
                continue;
            };
            let src_res = if need_plan {
                self.upstream
                    .open_read(ctx, cand_path.as_ref())
                    .await
                    .map(|(m, p)| (m, Some(p)))
            } else {
                self.upstream
                    .lookup(ctx, cand_path.as_ref())
                    .await
                    .map(|m| (m, None))
            };
            let Ok((src_meta, opt_plan)) = src_res else {
                continue;
            };
            let Some((plugin, policy, probe, opened_plan)) = self
                .probe_source(ctx, cand_path.as_ref(), &src_meta, opt_plan)
                .await?
            else {
                continue;
            };
            let Some(in_ext) = policy.matched_input_ext(&src_meta.canonical_name, self.match_case)
            else {
                continue;
            };
            if !ends_with_ext(req_name, &policy.output_ext, self.match_case) {
                continue;
            }
            // Valid as appended name if naming == Append OR if replaced name collides with a real upstream entry!
            let valid_append = match self.naming {
                OutputNaming::Append => true,
                OutputNaming::Replace => {
                    let replaced =
                        Self::compute_replaced_name(&src_meta.canonical_name, in_ext, &policy.output_ext);
                    if let Ok(rep_path) = parent.join_segment(&replaced) {
                        self.upstream.lookup(ctx, rep_path.as_ref()).await.is_ok()
                    } else {
                        false
                    }
                }
            };
            if !valid_append {
                continue;
            }
            let vname: Arc<str> =
                Arc::from(Self::compute_appended_name(&src_meta.canonical_name, &policy.output_ext));
            let vmeta = self.derive_virtual_meta(
                &src_meta,
                vname,
                plugin.plugin_hash(),
                policy.policy_hash,
                &probe,
            );
            let plan = if need_plan {
                let src_plan = match opened_plan {
                    Some(p) => p,
                    None => self.upstream.open_read(ctx, cand_path.as_ref()).await?.1,
                };
                Some(self.make_virtual_plan(
                    &src_meta,
                    cand_path.as_ref(),
                    src_plan,
                    plugin,
                    policy,
                    probe,
                ))
            } else {
                None
            };
            return Ok(Some((vmeta, plan)));
        }

        // Candidate 2: Replace naming (`foo.wav` -> `foo.hca` or `foo.HCA` when `!match_case`).
        if self.naming == OutputNaming::Replace {
            let try_upper = !self.match_case && !self.is_case_insensitive();
            for m in self.ext_mappings.iter() {
                if !ends_with_ext(req_name, &m.output_ext, self.match_case) {
                    continue;
                }
                let stem = &req_name[..req_name.len() - m.output_ext.len()];
                if stem.is_empty() {
                    continue;
                }
                let upper_ext = try_upper.then(|| m.input_ext.to_ascii_uppercase());
                let ext_variants: [Option<&str>; 2] = [
                    Some(m.input_ext.as_ref()),
                    upper_ext
                        .as_deref()
                        .filter(|u| *u != m.input_ext.as_ref()),
                ];
                for in_ext_cand in ext_variants.into_iter().flatten() {
                    let cand_name = format!("{stem}{in_ext_cand}");
                    let Ok(cand_path) = parent.join_segment(&cand_name) else {
                        continue;
                    };
                    let src_res = if need_plan {
                        self.upstream
                            .open_read(ctx, cand_path.as_ref())
                            .await
                            .map(|(m, p)| (m, Some(p)))
                    } else {
                        self.upstream
                            .lookup(ctx, cand_path.as_ref())
                            .await
                            .map(|m| (m, None))
                    };
                    let Ok((src_meta, opt_plan)) = src_res else {
                        continue;
                    };
                    let Some((plugin, policy, probe, opened_plan)) = self
                        .probe_source(ctx, cand_path.as_ref(), &src_meta, opt_plan)
                        .await?
                    else {
                        continue;
                    };
                    let Some(in_ext) =
                        policy.matched_input_ext(&src_meta.canonical_name, self.match_case)
                    else {
                        continue;
                    };
                    if !ends_with_ext(req_name, &policy.output_ext, self.match_case) {
                        continue;
                    }
                    let vname: Arc<str> = Arc::from(Self::compute_replaced_name(
                        &src_meta.canonical_name,
                        in_ext,
                        &policy.output_ext,
                    ));
                    let vmeta = self.derive_virtual_meta(
                        &src_meta,
                        vname,
                        plugin.plugin_hash(),
                        policy.policy_hash,
                        &probe,
                    );
                    let plan = if need_plan {
                        let src_plan = match opened_plan {
                            Some(p) => p,
                            None => self.upstream.open_read(ctx, cand_path.as_ref()).await?.1,
                        };
                        Some(self.make_virtual_plan(
                            &src_meta,
                            cand_path.as_ref(),
                            src_plan,
                            plugin,
                            policy,
                            probe,
                        ))
                    } else {
                        None
                    };
                    return Ok(Some((vmeta, plan)));
                }
            }
            // Mixed-case suffix fallback on CaseSensitive upstreams when `!match_case`
            // (e.g. `track.Hca` listed as `track.wav` must still resolve on `lookup`/`open_read`).
            if try_upper
                && self
                    .ext_mappings
                    .iter()
                    .any(|m| ends_with_ext(req_name, &m.output_ext, false))
                && let Ok(entries) = self.upstream.list(ctx, parent.as_ref(), None).await
            {
                for src_meta in entries {
                    if !src_meta.is_blob() {
                        continue;
                    }
                    let cname = src_meta.canonical_name.as_ref();
                    let matches_mixed = self.ext_mappings.iter().any(|m| {
                        if !ends_with_ext(req_name, &m.output_ext, false) {
                            return false;
                        }
                        let stem = &req_name[..req_name.len() - m.output_ext.len()];
                        !stem.is_empty()
                            && cname.len() == stem.len() + m.input_ext.len()
                            && cname.starts_with(stem)
                            && ends_with_ext(cname, &m.input_ext, false)
                    });
                    if !matches_mixed {
                        continue;
                    }
                    let Ok(cand_path) = parent.join_segment(cname) else {
                        continue;
                    };
                    let opt_plan = if need_plan {
                        match self.upstream.open_read(ctx, cand_path.as_ref()).await {
                            Ok((_, p)) => Some(p),
                            Err(_) => continue,
                        }
                    } else {
                        None
                    };
                    let Some((plugin, policy, probe, opened_plan)) = self
                        .probe_source(ctx, cand_path.as_ref(), &src_meta, opt_plan)
                        .await?
                    else {
                        continue;
                    };
                    let Some(in_ext) =
                        policy.matched_input_ext(&src_meta.canonical_name, self.match_case)
                    else {
                        continue;
                    };
                    if !ends_with_ext(req_name, &policy.output_ext, self.match_case) {
                        continue;
                    }
                    let vname: Arc<str> = Arc::from(Self::compute_replaced_name(
                        &src_meta.canonical_name,
                        in_ext,
                        &policy.output_ext,
                    ));
                    let vmeta = self.derive_virtual_meta(
                        &src_meta,
                        vname,
                        plugin.plugin_hash(),
                        policy.policy_hash,
                        &probe,
                    );
                    let plan = if need_plan {
                        let src_plan = match opened_plan {
                            Some(p) => p,
                            None => self.upstream.open_read(ctx, cand_path.as_ref()).await?.1,
                        };
                        Some(self.make_virtual_plan(
                            &src_meta,
                            cand_path.as_ref(),
                            src_plan,
                            plugin,
                            policy,
                            probe,
                        ))
                    } else {
                        None
                    };
                    return Ok(Some((vmeta, plan)));
                }
            }
        }

        Ok(None)
    }

    fn make_virtual_plan(
        &self,
        src_meta: &NodeMeta,
        src_path: VfsPathRef<'_>,
        src_plan: BlobPlan,
        plugin: Arc<WasmModule>,
        policy: WasmPolicy,
        probe: ProbeOutput,
    ) -> BlobPlan {
        let src_size = src_meta.blob_size().unwrap_or(0);
        let fp = src_meta.blob_fingerprint().unwrap_or(BlobFingerprint {
            key: src_meta.key,
            size: Some(src_size),
            modified: src_meta.timestamps.modified,
            changed: src_meta.timestamps.changed,
            transform_hash: 0,
        });
        let attrs_hash = src_meta.attrs_hash();
        let cookie = Self::source_cookie(
            fp,
            attrs_hash ^ probe.sibling_deps_tag,
            plugin.plugin_hash(),
            policy.policy_hash,
        );
        let call_params = Self::build_call_params(&policy, src_path, &src_meta.canonical_name);
        let out_size = probe.out_size;
        let reader = Arc::new(WasmBlobReader {
            plugin,
            src_plan,
            src_size,
            cookie,
            upstream: Arc::clone(&self.upstream),
            parent_dir: parent_dir_of(src_path),
            probe_state: probe.probe_state,
            params: Arc::new(call_params),
            attrs: src_meta.attrs.clone(),
            out_size,
            pool: Arc::clone(&self.pool),
        });
        BlobPlan::from_reader(reader, LogicalRange::exact(0, out_size))
    }
}

struct WasmBlobReader {
    plugin: Arc<WasmModule>,
    src_plan: BlobPlan,
    src_size: u64,
    cookie: u64,
    upstream: Arc<dyn FsNode>,
    parent_dir: VfsPath,
    probe_state: Bytes,
    params: Arc<BTreeMap<String, String>>,
    attrs: Option<NodeAttrs>,
    out_size: u64,
    pool: Arc<WasmProbePool>,
}

impl BlobReader for WasmBlobReader {
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        ctx.cancel.check()?;
        if dst.is_empty() || offset >= self.out_size {
            return Ok(ReadIntoOut::Filled(0));
        }
        self.pool.read_calls.fetch_add(1, Ordering::Relaxed);
        let want = ((self.out_size - offset) as usize).min(dst.len());
        let n = self.plugin.read_range_blocking(
            self.src_plan.clone(),
            self.src_size,
            self.cookie,
            Arc::clone(&self.upstream),
            self.parent_dir.clone(),
            &self.probe_state,
            &self.params,
            self.attrs.clone(),
            offset,
            &mut dst[..want],
            ctx,
        )?;
        Ok(ReadIntoOut::Filled(n))
    }

    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 || offset >= self.out_size {
            return MaybeAsync::ready(Ok(Bytes::new()));
        }
        self.pool.read_calls.fetch_add(1, Ordering::Relaxed);
        let want = ((self.out_size - offset) as usize).min(len);
        let plugin = Arc::clone(&self.plugin);
        let src_plan = self.src_plan.clone();
        let src_size = self.src_size;
        let cookie = self.cookie;
        let upstream = Arc::clone(&self.upstream);
        let parent_dir = self.parent_dir.clone();
        let probe_state = self.probe_state.clone();
        let params = Arc::clone(&self.params);
        let attrs = self.attrs.clone();
        let ctx = ctx.clone();

        MaybeAsync::pending(async move {
            blocking::unblock(move || {
                let mut buf = vec![0u8; want];
                let n = plugin.read_range_blocking(
                    src_plan,
                    src_size,
                    cookie,
                    upstream,
                    parent_dir,
                    &probe_state,
                    &params,
                    attrs,
                    offset,
                    &mut buf,
                    &ctx,
                )?;
                buf.truncate(n);
                Ok(Bytes::from(buf))
            })
            .await
        })
    }
}

impl FsNode for WasmNode {
    fn capabilities(&self) -> Capabilities {
        let mut caps = self.upstream.capabilities();
        caps.mutability = Mutability::ReadOnly;
        caps
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let (this, ctx, owned) = (self.clone(), ctx.clone(), path.to_owned_path());
        MaybeAsync::pending(async move {
            match this.upstream.lookup(&ctx, owned.as_ref()).await {
                Ok(meta) => {
                    if !meta.is_blob() {
                        return Ok(this.derive_passthrough_meta(meta));
                    }
                    let Some((plugin, policy, probe, _)) =
                        this.probe_source(&ctx, owned.as_ref(), &meta, None).await?
                    else {
                        return Ok(this.derive_passthrough_meta(meta));
                    };
                    let in_place = policy
                        .matched_input_ext(&meta.canonical_name, this.match_case)
                        .is_some_and(|in_ext| {
                            this.naming == OutputNaming::Replace
                                && in_ext.eq_ignore_ascii_case(&policy.output_ext)
                        });
                    if in_place {
                        return Ok(this.derive_virtual_meta(
                            &meta,
                            Arc::clone(&meta.canonical_name),
                            plugin.plugin_hash(),
                            policy.policy_hash,
                            &probe,
                        ));
                    }
                    if this.keep_original {
                        return Ok(this.derive_passthrough_meta(meta));
                    }
                    Err(VfsError::not_found(format!(
                        "file '{}' is virtually transcoded to '*{}'",
                        meta.canonical_name, policy.output_ext
                    )))
                }
                Err(e) if e.kind() == VfsErrorKind::NotFound => {
                    if let Some((vmeta, _)) =
                        this.resolve_virtual_target(&ctx, owned.as_ref(), false).await?
                    {
                        Ok(vmeta)
                    } else {
                        Err(e)
                    }
                }
                Err(e) => Err(e),
            }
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
        let (this, ctx, owned) = (self.clone(), ctx.clone(), path.to_owned_path());
        MaybeAsync::pending(async move {
            let upstream_items = this.upstream.list(&ctx, owned.as_ref(), None).await?;
            let real_names: HashSet<String> = upstream_items
                .iter()
                .map(|m| this.fold_name(&m.canonical_name))
                .collect();

            // Probe items in bounded concurrent batches so 200+ HCA folders list in milliseconds.
            let mut out = Vec::with_capacity(upstream_items.len());
            let cap = limit.unwrap_or(usize::MAX);
            for chunk in upstream_items.chunks(MAX_CONCURRENT_LIST_PROBES) {
                ctx.cancel.check()?;
                if out.len() >= cap {
                    break;
                }
                let mut futs = Vec::with_capacity(chunk.len());
                for m in chunk {
                    let this_c = this.clone();
                    let ctx_c = ctx.clone();
                    let parent_c = owned.clone();
                    let m_c = m.clone();
                    futs.push(async move {
                        if !m_c.is_blob() {
                            return Ok((m_c, None));
                        }
                        let Ok(child_path) = parent_c.join_segment(&m_c.canonical_name) else {
                            return Ok((m_c, None));
                        };
                        let probed = this_c
                            .probe_source(&ctx_c, child_path.as_ref(), &m_c, None)
                            .await?;
                        Ok::<_, VfsError>((m_c, probed))
                    });
                }

                // Drive the small batch concurrently on the current task via futures_lite::future::zip / join.
                let results = join_batch(futs).await?;
                for (m, probed) in results {
                    if out.len() >= cap {
                        break;
                    }
                    let Some((plugin, policy, probe, _)) = probed else {
                        out.push(this.derive_passthrough_meta(m));
                        continue;
                    };
                    let in_ext = policy
                        .matched_input_ext(&m.canonical_name, this.match_case)
                        .unwrap_or("");
                    let in_place = this.naming == OutputNaming::Replace
                        && in_ext.eq_ignore_ascii_case(&policy.output_ext);

                    if in_place {
                        out.push(this.derive_virtual_meta(
                            &m,
                            Arc::clone(&m.canonical_name),
                            plugin.plugin_hash(),
                            policy.policy_hash,
                            &probe,
                        ));
                        continue;
                    }

                    let vname_str = match this.naming {
                        OutputNaming::Append => {
                            Self::compute_appended_name(&m.canonical_name, &policy.output_ext)
                        }
                        OutputNaming::Replace => {
                            let rep = Self::compute_replaced_name(
                                &m.canonical_name,
                                in_ext,
                                &policy.output_ext,
                            );
                            if real_names.contains(&this.fold_name(&rep)) {
                                Self::compute_appended_name(&m.canonical_name, &policy.output_ext)
                            } else {
                                rep
                            }
                        }
                    };

                    if this.keep_original {
                        out.push(this.derive_passthrough_meta(m.clone()));
                        if out.len() >= cap {
                            break;
                        }
                    }
                    out.push(this.derive_virtual_meta(
                        &m,
                        Arc::from(vname_str),
                        plugin.plugin_hash(),
                        policy.policy_hash,
                        &probe,
                    ));
                }
            }
            Ok(out)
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
        let (this, ctx, owned) = (self.clone(), ctx.clone(), path.to_owned_path());
        MaybeAsync::pending(async move {
            match this.upstream.open_read(&ctx, owned.as_ref()).await {
                Ok((meta, plan)) => {
                    if !meta.is_blob() {
                        return Ok((this.derive_passthrough_meta(meta), plan));
                    }
                    let Some((plugin, policy, probe, opened)) = this
                        .probe_source(&ctx, owned.as_ref(), &meta, Some(plan.clone()))
                        .await?
                    else {
                        return Ok((this.derive_passthrough_meta(meta), plan));
                    };
                    let in_place = policy
                        .matched_input_ext(&meta.canonical_name, this.match_case)
                        .is_some_and(|in_ext| {
                            this.naming == OutputNaming::Replace
                                && in_ext.eq_ignore_ascii_case(&policy.output_ext)
                        });
                    if in_place {
                        let vmeta = this.derive_virtual_meta(
                            &meta,
                            Arc::clone(&meta.canonical_name),
                            plugin.plugin_hash(),
                            policy.policy_hash,
                            &probe,
                        );
                        let vplan = this.make_virtual_plan(
                            &meta,
                            owned.as_ref(),
                            opened.unwrap_or(plan),
                            plugin,
                            policy,
                            probe,
                        );
                        return Ok((vmeta, vplan));
                    }
                    if this.keep_original {
                        return Ok((this.derive_passthrough_meta(meta), plan));
                    }
                    Err(VfsError::not_found(format!(
                        "file '{}' is virtually transcoded to '*{}'",
                        meta.canonical_name, policy.output_ext
                    )))
                }
                Err(e) if e.kind() == VfsErrorKind::NotFound => {
                    if let Some((vmeta, Some(vplan))) =
                        this.resolve_virtual_target(&ctx, owned.as_ref(), true).await?
                    {
                        Ok((vmeta, vplan))
                    } else {
                        Err(e)
                    }
                }
                Err(e) => Err(e),
            }
        })
    }

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        self.upstream
            .volume_space_hint(ctx)
            .map(|opt| opt.map(VolumeSpace::as_read_only))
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
