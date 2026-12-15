use std::fmt;
use std::sync::Arc;

use anymount_core::{
    BasicAttrPatch, BlobPlan, Capabilities, CreateDisposition, DeleteKind, FsNode, IoCtx,
    MaybeAsync, MutableBlobHandle, NodeMeta, VfsError, VfsPathRef, VfsResult, VolumeSpace,
};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::{RegexSet, RegexSetBuilder};

fn escape_glob_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Complete declarative configuration for [`FilterNode`] supporting literal names/suffixes,
/// native glob expressions (`*`, `?`, `[a-z]`, `{a,b}`, `**`), and linear-time regex sets
/// (both blacklist excludes and optional whitelist includes).
#[derive(Debug, Clone, Default)]
pub struct FilterRules {
    pub exclude_names: Vec<String>,
    pub exclude_suffixes: Vec<String>,
    pub exclude_globs: Vec<String>,
    pub include_globs: Vec<String>,
    pub exclude_regex: Vec<String>,
    pub include_regex: Vec<String>,
    pub ignore_os_junk: bool,
    pub case_sensitive: bool,
}

#[derive(Debug)]
struct CompiledFilter {
    exclude_seg_globs: GlobSet,
    exclude_path_globs: GlobSet,
    exclude_regex: Option<RegexSet>,
    has_path_exclude: bool,
    has_includes: bool,
    include_seg_globs: GlobSet,
    include_path_globs: GlobSet,
    include_regex: Option<RegexSet>,
    rule_count: usize,
}

impl CompiledFilter {
    fn compile(rules: &FilterRules) -> Result<Self, String> {
        let mut ex_seg = GlobSetBuilder::new();
        let mut ex_path = GlobSetBuilder::new();
        let mut in_seg = GlobSetBuilder::new();
        let mut in_path = GlobSetBuilder::new();
        let mut rule_count = 0usize;
        let mut has_path_exclude = false;

        let build_glob = |pat: &str, literal_sep: bool| {
            GlobBuilder::new(pat)
                .case_insensitive(!rules.case_sensitive)
                .literal_separator(literal_sep)
                .build()
                .map_err(|e| format!("invalid glob pattern '{pat}': {e}"))
        };

        for name in &rules.exclude_names {
            ex_seg.add(build_glob(&escape_glob_literal(name), true)?);
            rule_count += 1;
        }
        if rules.ignore_os_junk {
            for junk in [".DS_Store", "Thumbs.db", "desktop.ini", "._*"] {
                ex_seg.add(build_glob(junk, true)?);
                rule_count += 1;
            }
        }
        for suf in &rules.exclude_suffixes {
            let pat = format!("*{}", escape_glob_literal(suf));
            ex_seg.add(build_glob(&pat, true)?);
            rule_count += 1;
        }

        for raw in &rules.exclude_globs {
            let pat = raw.trim().trim_start_matches('/');
            if pat.is_empty() {
                continue;
            }
            if !pat.contains('/') {
                ex_seg.add(build_glob(pat, true)?);
            } else {
                ex_path.add(build_glob(pat, false)?);
                has_path_exclude = true;
            }
            rule_count += 1;
        }

        let exclude_regex = if rules.exclude_regex.is_empty() {
            None
        } else {
            let set = RegexSetBuilder::new(&rules.exclude_regex)
                .case_insensitive(!rules.case_sensitive)
                .build()
                .map_err(|e| format!("invalid exclude_regex: {e}"))?;
            rule_count += rules.exclude_regex.len();
            has_path_exclude = true;
            Some(set)
        };

        let mut has_includes = false;
        for raw in &rules.include_globs {
            let pat = raw.trim().trim_start_matches('/');
            if pat.is_empty() {
                continue;
            }
            has_includes = true;
            if !pat.contains('/') {
                in_seg.add(build_glob(pat, true)?);
            } else {
                in_path.add(build_glob(pat, false)?);
            }
            rule_count += 1;
        }

        let include_regex = if rules.include_regex.is_empty() {
            None
        } else {
            let set = RegexSetBuilder::new(&rules.include_regex)
                .case_insensitive(!rules.case_sensitive)
                .build()
                .map_err(|e| format!("invalid include_regex: {e}"))?;
            has_includes = true;
            rule_count += rules.include_regex.len();
            Some(set)
        };

        Ok(Self {
            exclude_seg_globs: ex_seg.build().map_err(|e| e.to_string())?,
            exclude_path_globs: ex_path.build().map_err(|e| e.to_string())?,
            exclude_regex,
            has_path_exclude,
            has_includes,
            include_seg_globs: in_seg.build().map_err(|e| e.to_string())?,
            include_path_globs: in_path.build().map_err(|e| e.to_string())?,
            include_regex,
            rule_count,
        })
    }

    fn is_segment_excluded(&self, seg: &str) -> bool {
        if self.exclude_seg_globs.is_match(seg) {
            return true;
        }
        if let Some(ref rx) = self.exclude_regex
            && rx.is_match(seg)
        {
            return true;
        }
        false
    }

    fn matches_path_exclude(&self, rel: &str) -> bool {
        self.exclude_path_globs.is_match(rel)
            || self.exclude_regex.as_ref().is_some_and(|rx| rx.is_match(rel))
    }

    /// Checks whether `path` (or any of its ancestor directories) is blocked by exclude rules.
    fn is_path_excluded(&self, path: VfsPathRef<'_>) -> bool {
        if path.is_root() {
            return false;
        }
        if path.segments().any(|seg| self.is_segment_excluded(seg)) {
            return true;
        }
        if self.has_path_exclude {
            let rel = path.as_str();
            if self.matches_path_exclude(rel) {
                return true;
            }
            // Also check ancestor directory prefixes (e.g. `exclude_globs = ["build/**"]` or `exclude_regex = ["^secret"]`).
            for (idx, b) in rel.bytes().enumerate() {
                if b == b'/' && self.matches_path_exclude(&rel[..idx]) {
                    return true;
                }
            }
        }
        false
    }

    /// Checks whether a **file** matches configured whitelist include rules (always true when no
    /// include rules are configured). Directories stay traversable unless explicitly excluded.
    fn is_file_included(&self, rel: &str, name: &str) -> bool {
        if !self.has_includes {
            return true;
        }
        if self.include_seg_globs.is_match(name) || self.include_path_globs.is_match(rel) {
            return true;
        }
        if let Some(ref rx) = self.include_regex
            && (rx.is_match(rel) || rx.is_match(name))
        {
            return true;
        }
        false
    }
}

/// Declarative path/name filter operator supporting literal excludes, native `globset` globs,
/// and linear-time `regex` blacklist/whitelist sets.
/// Never pushes `limit` to upstream so filtered-out items never cause false-empty results.
#[derive(Clone)]
pub struct FilterNode {
    upstream: Arc<dyn FsNode>,
    compiled: Arc<CompiledFilter>,
}

impl fmt::Debug for FilterNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilterNode")
            .field("rule_count", &self.compiled.rule_count)
            .finish()
    }
}

impl FilterNode {
    pub fn new(
        upstream: Arc<dyn FsNode>,
        exclude_names: Vec<String>,
        exclude_suffixes: Vec<String>,
        ignore_os_junk: bool,
        case_sensitive: bool,
    ) -> Self {
        Self::try_from_rules(
            upstream,
            FilterRules {
                exclude_names,
                exclude_suffixes,
                ignore_os_junk,
                case_sensitive,
                ..Default::default()
            },
        )
        .expect("escaped literal filter rules always compile")
    }

    pub fn validate_rules(rules: &FilterRules) -> Result<(), String> {
        CompiledFilter::compile(rules).map(|_| ())
    }

    pub fn try_from_rules(upstream: Arc<dyn FsNode>, rules: FilterRules) -> Result<Self, String> {
        let compiled = CompiledFilter::compile(&rules)?;
        Ok(Self {
            upstream,
            compiled: Arc::new(compiled),
        })
    }

    fn is_path_excluded(&self, path: VfsPathRef<'_>) -> bool {
        self.compiled.is_path_excluded(path)
    }

    fn is_file_path_allowed(&self, path: VfsPathRef<'_>) -> bool {
        if self.compiled.is_path_excluded(path) {
            return false;
        }
        if path.is_root() || !self.compiled.has_includes {
            return true;
        }
        let rel = path.as_str();
        let name = rel.rsplit('/').next().unwrap_or(rel);
        self.compiled.is_file_included(rel, name)
    }
}

impl FsNode for FilterNode {
    fn capabilities(&self) -> Capabilities {
        self.upstream.capabilities()
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if self.is_path_excluded(path) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        if !self.compiled.has_includes || path.is_root() {
            return self.upstream.lookup(ctx, path);
        }
        let this = self.clone();
        let rel = path.as_str().to_string();
        self.upstream.lookup(ctx, path).map(move |res| {
            res.and_then(|meta| {
                if !meta.is_dir() && !this.compiled.is_file_included(&rel, &meta.canonical_name) {
                    Err(VfsError::not_found(format!("filtered out: /{rel}")))
                } else {
                    Ok(meta)
                }
            })
        })
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        if self.is_path_excluded(path) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        let cap = limit.unwrap_or(usize::MAX);
        let this = self.clone();
        let dir_prefix = path.as_str().to_string();
        // Never push `limit` past filter!
        self.upstream.list(ctx, path, None).map(move |res| {
            res.map(|v| {
                v.into_iter()
                    .filter(|m| {
                        let name = m.canonical_name.as_ref();
                        if this.compiled.is_segment_excluded(name) {
                            return false;
                        }
                        if !this.compiled.has_path_exclude && !this.compiled.has_includes {
                            return true;
                        }
                        let child_rel = if dir_prefix.is_empty() {
                            std::borrow::Cow::Borrowed(name)
                        } else {
                            std::borrow::Cow::Owned(format!("{dir_prefix}/{name}"))
                        };
                        if this.compiled.has_path_exclude
                            && this.compiled.matches_path_exclude(child_rel.as_ref())
                        {
                            return false;
                        }
                        if !m.is_dir() && !this.compiled.is_file_included(child_rel.as_ref(), name)
                        {
                            return false;
                        }
                        true
                    })
                    .take(cap)
                    .collect()
            })
        })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        if !self.is_file_path_allowed(path) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        self.upstream.open_read(ctx, path)
    }

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        self.upstream.volume_space_hint(ctx)
    }

    fn open_mutable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        disposition: CreateDisposition,
        read_access: bool,
    ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)>> {
        if !self.is_file_path_allowed(path) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        self.upstream
            .open_mutable(ctx, path, disposition, read_access)
    }

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if self.is_path_excluded(path) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        self.upstream.create_dir(ctx, path)
    }

    fn check_deletable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        if self.is_path_excluded(path) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        self.upstream.check_deletable(ctx, path, kind)
    }

    fn delete(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        if self.is_path_excluded(path) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        self.upstream.delete(ctx, path, kind)
    }

    fn rename(
        &self,
        ctx: &IoCtx,
        from: VfsPathRef<'_>,
        to: VfsPathRef<'_>,
        replace_if_exists: bool,
    ) -> MaybeAsync<VfsResult<()>> {
        if self.is_path_excluded(from) || self.is_path_excluded(to) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!(
                "filtered out: {from} -> {to}"
            ))));
        }
        self.upstream.rename(ctx, from, to, replace_if_exists)
    }

    fn set_basic_attrs(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        patch: BasicAttrPatch,
    ) -> MaybeAsync<VfsResult<()>> {
        if self.is_path_excluded(path) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        self.upstream.set_basic_attrs(ctx, path, patch)
    }
}
