use std::fmt;
use std::sync::Arc;

use anymount_core::{
    BasicAttrPatch, BlobPlan, Capabilities, CreateDisposition, DeleteKind, FsNode, IoCtx,
    MaybeAsync, MutableBlobHandle, NodeMeta, VfsError, VfsPathRef, VfsResult, VolumeSpace,
};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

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

/// Declarative path/name filter operator (`exclude_names` / `exclude_suffixes` / `ignore_os_junk`
/// preset) backed by a compiled `globset::GlobSet` automaton (zero per-lookup heap allocations).
/// Never pushes `limit` to upstream so filtered-out items never cause false-empty results.
#[derive(Clone)]
pub struct FilterNode {
    upstream: Arc<dyn FsNode>,
    excluded: Arc<GlobSet>,
    rule_count: usize,
}

impl fmt::Debug for FilterNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilterNode")
            .field("rule_count", &self.rule_count)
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
        let mut builder = GlobSetBuilder::new();
        let mut count = 0usize;

        let mut add_pattern = |pat: &str| {
            if let Ok(glob) = GlobBuilder::new(pat)
                .case_insensitive(!case_sensitive)
                .literal_separator(true)
                .build()
            {
                builder.add(glob);
                count += 1;
            }
        };

        for name in &exclude_names {
            add_pattern(&escape_glob_literal(name));
        }
        if ignore_os_junk {
            for junk in [".DS_Store", "Thumbs.db", "desktop.ini", "._*"] {
                add_pattern(junk);
            }
        }
        for suf in &exclude_suffixes {
            let pat = format!("*{}", escape_glob_literal(suf));
            add_pattern(&pat);
        }

        let excluded = builder
            .build()
            .expect("escaped globset patterns always compile");
        Self {
            upstream,
            excluded: Arc::new(excluded),
            rule_count: count,
        }
    }

    fn is_name_allowed(&self, name: &str) -> bool {
        !self.excluded.is_match(name)
    }

    fn is_path_allowed(&self, path: VfsPathRef<'_>) -> bool {
        path.segments().all(|seg| self.is_name_allowed(seg))
    }
}

impl FsNode for FilterNode {
    fn capabilities(&self) -> Capabilities {
        self.upstream.capabilities()
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if !self.is_path_allowed(path) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        self.upstream.lookup(ctx, path)
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        if !self.is_path_allowed(path) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        let cap = limit.unwrap_or(usize::MAX);
        // Never push `limit` past filter!
        let this = self.clone();
        self.upstream.list(ctx, path, None).map(move |res| {
            res.map(|v| {
                v.into_iter()
                    .filter(|m| this.is_name_allowed(&m.canonical_name))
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
        if !self.is_path_allowed(path) {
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
        if !self.is_path_allowed(path) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        self.upstream
            .open_mutable(ctx, path, disposition, read_access)
    }

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if !self.is_path_allowed(path) {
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
        if !self.is_path_allowed(path) {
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
        if !self.is_path_allowed(path) {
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
        if !self.is_path_allowed(from) || !self.is_path_allowed(to) {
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
        if !self.is_path_allowed(path) {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        self.upstream.set_basic_attrs(ctx, path, patch)
    }
}
