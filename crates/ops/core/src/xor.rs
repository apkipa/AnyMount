use std::fmt;
use std::sync::Arc;

use anymount_core::{
    BlobPlan, Capabilities, FsNode, InPlaceKernel, IoCtx, MaybeAsync, MergePolicy, Mutability,
    NodeKey, NodeKind, NodeMeta, PathRule, PathRuleSet, VfsPathRef, VfsResult, VolumeSpace,
    XorRepeatingKeyKernel,
};

/// Effective per-path XOR policy resolved by [`PathRuleSet`].
#[derive(Clone)]
pub struct XorPolicy {
    pub enabled: bool,
    pub kernel: Option<Arc<XorRepeatingKeyKernel>>,
    pub transform_tag: u64,
}

impl fmt::Debug for XorPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XorPolicy")
            .field("enabled", &self.enabled)
            .field("key_len", &self.kernel.as_ref().map(|k| k.key().len()))
            .finish()
    }
}

/// Per-path override patch for [`XorNode`] (`Debug` redacts key bytes).
#[derive(Clone, Default)]
pub struct XorPolicyPatch {
    pub enabled: Option<bool>,
    /// Pre-validated `(kernel, transform_tag)` pair; `None` leaves inherited key unchanged.
    pub kernel: Option<(Arc<XorRepeatingKeyKernel>, u64)>,
}

impl fmt::Debug for XorPolicyPatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XorPolicyPatch")
            .field("enabled", &self.enabled)
            .field(
                "key_len",
                &self.kernel.as_ref().map(|(k, _)| k.key().len()),
            )
            .finish()
    }
}

impl XorPolicyPatch {
    pub fn from_key(
        enabled: Option<bool>,
        key: Option<Arc<[u8]>>,
        scope_tag: u64,
    ) -> VfsResult<Self> {
        let kernel = match key {
            Some(bytes) => {
                let tag = compute_xor_tag(scope_tag, &bytes);
                let k = Arc::new(XorRepeatingKeyKernel::try_new(bytes)?);
                Some((k, tag))
            }
            None => None,
        };
        Ok(Self { enabled, kernel })
    }
}

impl MergePolicy for XorPolicy {
    type Patch = XorPolicyPatch;

    fn apply_patch(&mut self, patch: &Self::Patch) {
        if let Some(enabled) = patch.enabled {
            self.enabled = enabled;
        }
        if let Some((ref k, tag)) = patch.kernel {
            self.kernel = Some(Arc::clone(k));
            self.transform_tag = tag;
            // Setting a key in a rule without explicitly setting `enabled = false` activates it.
            if patch.enabled.is_none() {
                self.enabled = true;
            }
        }
    }
}

fn compute_xor_tag(scope_tag: u64, key: &[u8]) -> u64 {
    NodeKey::ROOT_SEED
        .derive(scope_tag)
        .derive_bytes(key)
        .as_u64()
}

/// Repeating-key XOR operator supporting single-Blob roots, Tree broadcasting, optional suffix
/// filtering, and cascading per-path [`PathRuleSet`] key/enable overrides.
/// Preserves zero-copy Stage 1 algebraic kernel folding on `BlobPlan` and domain-isolates `NodeKey`.
#[derive(Clone)]
pub struct XorNode {
    upstream: Arc<dyn FsNode>,
    rules: PathRuleSet<XorPolicy>,
    scope_tag: u64,
    suffix_filter: Option<Arc<str>>,
    match_case: bool,
}

impl fmt::Debug for XorNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XorNode")
            .field("rules", &self.rules)
            .field("scope_tag", &self.scope_tag)
            .field("suffix_filter", &self.suffix_filter)
            .finish()
    }
}

impl XorNode {
    pub fn try_new(
        upstream: Arc<dyn FsNode>,
        key: Arc<[u8]>,
        scope_tag: u64,
        suffix_filter: Option<Arc<str>>,
        match_case: bool,
    ) -> VfsResult<Self> {
        let transform_tag = compute_xor_tag(scope_tag, &key);
        let kernel = Arc::new(XorRepeatingKeyKernel::try_new(key)?);
        let base = XorPolicy {
            enabled: true,
            kernel: Some(kernel),
            transform_tag,
        };
        Ok(Self {
            upstream,
            rules: PathRuleSet::base_only(base),
            scope_tag,
            suffix_filter,
            match_case,
        })
    }

    /// Creates an [`XorNode`] with an optional base key (e.g. `enabled = false` base + per-path
    /// `rules`) and cascading per-path override rules inheriting upstream [`anymount_core::CaseSemantics`].
    pub fn try_new_with_rules(
        upstream: Arc<dyn FsNode>,
        enabled: bool,
        base_key: Option<Arc<[u8]>>,
        scope_tag: u64,
        suffix_filter: Option<Arc<str>>,
        match_case: bool,
        rules: Vec<PathRule<XorPolicyPatch>>,
    ) -> Result<Self, String> {
        let (kernel, transform_tag) = match base_key {
            Some(bytes) => {
                let tag = compute_xor_tag(scope_tag, &bytes);
                let k = XorRepeatingKeyKernel::try_new(bytes).map_err(|e| e.to_string())?;
                (Some(Arc::new(k)), tag)
            }
            None => (None, 0),
        };
        let base = XorPolicy {
            enabled,
            kernel,
            transform_tag,
        };
        let semantics = upstream.capabilities().case_semantics;
        let compiled = PathRuleSet::compile_for_semantics(base, rules, semantics)?;
        Ok(Self {
            upstream,
            rules: compiled,
            scope_tag,
            suffix_filter,
            match_case,
        })
    }

    fn matches_name(&self, name: &str) -> bool {
        let Some(suffix) = &self.suffix_filter else {
            return true;
        };
        if self.match_case {
            name.ends_with(suffix.as_ref())
        } else {
            let nb = name.as_bytes();
            let sb = suffix.as_bytes();
            nb.len() >= sb.len() && nb[nb.len() - sb.len()..].eq_ignore_ascii_case(sb)
        }
    }

    fn resolve_active(&self, path: VfsPathRef<'_>) -> Option<(Arc<XorRepeatingKeyKernel>, u64)> {
        let name_ok = path
            .file_name()
            .map(|n| self.matches_name(n))
            .unwrap_or(self.suffix_filter.is_none());
        if !name_ok {
            return None;
        }
        let resolved = self.rules.resolve(path);
        let p = resolved.as_ref();
        if !p.enabled {
            return None;
        }
        p.kernel
            .as_ref()
            .map(|k| (Arc::clone(k), p.transform_tag))
    }

    fn transform_meta(&self, mut meta: NodeMeta, transform_tag: Option<u64>) -> NodeMeta {
        meta.key = meta.key.derive(self.scope_tag);
        if let Some(tag) = transform_tag
            && let NodeKind::Blob(blob) = meta.kind
        {
            meta.kind = NodeKind::Blob(blob.with_transform_tag(tag));
        }
        meta
    }
}

impl FsNode for XorNode {
    fn capabilities(&self) -> Capabilities {
        let mut caps = self.upstream.capabilities();
        caps.mutability = Mutability::ReadOnly;
        caps
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        let this = self.clone();
        let active_tag = self.resolve_active(path).map(|(_, tag)| tag);
        self.upstream.lookup(ctx, path).map(move |res| {
            res.map(|meta| {
                let tag = if meta.is_blob() { active_tag } else { None };
                this.transform_meta(meta, tag)
            })
        })
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        let this = self.clone();
        let parent = if self.rules.is_empty() {
            None
        } else {
            Some(path.to_owned_path())
        };
        self.upstream.list(ctx, path, limit).map(move |res| {
            res.map(|v| {
                v.into_iter()
                    .map(|m| {
                        let tag = if !m.is_blob() {
                            None
                        } else if let Some(ref p) = parent {
                            p.join_segment(&m.canonical_name)
                                .ok()
                                .and_then(|cp| this.resolve_active(cp.as_ref()))
                                .map(|(_, tag)| tag)
                        } else {
                            let base = this.rules.base();
                            if base.enabled
                                && base.kernel.is_some()
                                && this.matches_name(&m.canonical_name)
                            {
                                Some(base.transform_tag)
                            } else {
                                None
                            }
                        };
                        this.transform_meta(m, tag)
                    })
                    .collect()
            })
        })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        let this = self.clone();
        let active = self.resolve_active(path);
        self.upstream.open_read(ctx, path).map(move |res| {
            res.map(|(meta, plan)| {
                let Some((kernel, tag)) = (if meta.is_blob() { active } else { None }) else {
                    return (this.transform_meta(meta, None), plan);
                };
                let meta = this.transform_meta(meta, Some(tag));
                let k: Arc<dyn InPlaceKernel> = kernel as Arc<dyn InPlaceKernel>;
                let transformed = plan.with_kernel(k);
                (meta, transformed)
            })
        })
    }

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        self.upstream
            .volume_space_hint(ctx)
            .map(|opt| opt.map(VolumeSpace::as_read_only))
    }
}
