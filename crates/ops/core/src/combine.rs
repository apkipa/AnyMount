use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Arc;

use anymount_core::{
    BasicAttrPatch, BlobPlan, Capabilities, CaseSemantics, CreateDisposition, DeleteKind, FsNode,
    IoCtx, MaybeAsync, Mutability, MutableBlobHandle, NodeKey, NodeKind, NodeMeta, Timestamps,
    VfsError, VfsErrorKind, VfsPath, VfsPathRef, VfsResult, VolumeSpace,
};

#[derive(Clone)]
struct MountEntry {
    prefix: VfsPath,
    node: Arc<dyn FsNode>,
    scope_tag: u64,
}

fn seg_eq(a: &str, b: &str, fold_case: bool) -> bool {
    if !fold_case {
        a == b
    } else if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.to_lowercase() == b.to_lowercase()
    }
}

fn norm_key(s: &str, fold_case: bool) -> String {
    if fold_case {
        s.to_lowercase()
    } else {
        s.to_string()
    }
}

/// Segment-boundary prefix strip that respects `fold_case` without ever slicing the original
/// `&str` by byte offsets derived from `.to_lowercase()` (safe for Unicode characters whose
/// lowercase UTF-8 byte length differs, such as `'İ'`).
fn strip_prefix_folded<'a>(
    path: VfsPathRef<'a>,
    prefix: VfsPathRef<'_>,
    fold_case: bool,
) -> Option<VfsPathRef<'a>> {
    if !fold_case {
        return path.strip_prefix(prefix);
    }
    if prefix.is_root() {
        return Some(path);
    }
    let mut rest = path.as_str();
    for pseg in prefix.segments() {
        if rest.is_empty() {
            return None;
        }
        let (seg, next_rest) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx + 1..]),
            None => (rest, ""),
        };
        if !seg_eq(seg, pseg, true) {
            return None;
        }
        rest = next_rest;
    }
    Some(VfsPathRef::from_canonical(rest).expect("segment-aligned suffix of canonical path is valid"))
}

/// Multi-branch path mount table (`combine`) with nested prefix shadowing, virtual ancestor synthesis,
/// mountpoint delete/rename protection (`VfsErrorKind::Busy`), per-branch write delegation, and
/// domain-separated `NodeKey` per mount branch.
#[derive(Clone)]
pub struct CombineNode {
    /// Sorted by descending path length (longest prefix first).
    mounts: Arc<[MountEntry]>,
    /// Folded/canonical key -> canonical `VfsPath` of all mountpoints and their proper ancestors
    /// (protected from delete/rename with `Busy`).
    protected_paths: Arc<HashMap<String, VfsPath>>,
    seed: NodeKey,
    caps: Capabilities,
    fold_case: bool,
}

impl fmt::Debug for CombineNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let prefixes: Vec<&str> = self
            .mounts
            .iter()
            .map(|m| m.prefix.as_ref().as_str())
            .collect();
        f.debug_struct("CombineNode")
            .field("mounts", &prefixes)
            .field("caps", &self.caps)
            .finish()
    }
}

impl CombineNode {
    pub fn try_new(
        entries: Vec<(VfsPath, Arc<dyn FsNode>, u64)>,
        node_scope_tag: u64,
    ) -> VfsResult<Self> {
        let mut mounts: Vec<MountEntry> = entries
            .into_iter()
            .map(|(prefix, node, scope_tag)| MountEntry {
                prefix,
                node,
                scope_tag,
            })
            .collect();

        let mut caps = Capabilities {
            mutability: Mutability::ReadOnly,
            case_semantics: CaseSemantics::CaseSensitive,
        };
        if let Some(first) = mounts.first() {
            let mut joined = first.node.capabilities();
            for m in &mounts[1..] {
                joined = joined.join_branches(m.node.capabilities());
            }
            // Virtual ancestors are read-only if root itself isn't a writable mount.
            let root_mounted_writable = mounts
                .iter()
                .any(|m| m.prefix.is_root() && m.node.capabilities().mutability == Mutability::Writable);
            if !root_mounted_writable && joined.mutability == Mutability::Writable {
                joined.mutability = Mutability::Partial;
            }
            caps = joined;
        }
        let fold_case = caps.case_semantics == CaseSemantics::CaseInsensitive;

        // Check duplicate mount prefixes (respecting case-insensitive equivalence).
        let mut seen = HashMap::new();
        for m in &mounts {
            let k = norm_key(m.prefix.as_ref().as_str(), fold_case);
            if seen.insert(k, ()).is_some() {
                return Err(VfsError::new(
                    VfsErrorKind::AlreadyExists,
                    format!("duplicate combine mountpoint: {}", m.prefix),
                ));
            }
        }

        // Longest prefix (most segments / longest str) first for exact longest-prefix resolution.
        mounts.sort_by(|a, b| {
            b.prefix
                .as_ref()
                .as_str()
                .len()
                .cmp(&a.prefix.as_ref().as_str().len())
                .then_with(|| a.prefix.cmp(&b.prefix))
        });

        let mut protected = HashMap::new();
        protected.insert(String::new(), VfsPath::root());
        for m in &mounts {
            protected.insert(norm_key(m.prefix.as_ref().as_str(), fold_case), m.prefix.clone());
            for anc in m.prefix.as_ref().ancestors_top_down() {
                protected
                    .entry(norm_key(anc.as_str(), fold_case))
                    .or_insert_with(|| anc.to_owned_path());
            }
        }

        Ok(Self {
            mounts: Arc::from(mounts),
            protected_paths: Arc::new(protected),
            seed: NodeKey::ROOT_SEED.derive(node_scope_tag),
            caps,
            fold_case,
        })
    }

    fn resolve_mount<'a>(&self, path: VfsPathRef<'a>) -> Option<(&MountEntry, VfsPathRef<'a>)> {
        for m in self.mounts.iter() {
            if let Some(rel) = strip_prefix_folded(path, m.prefix.as_ref(), self.fold_case) {
                return Some((m, rel));
            }
        }
        None
    }

    fn canonical_protected_path(&self, path: VfsPathRef<'_>) -> Option<&VfsPath> {
        let key = norm_key(path.as_str(), self.fold_case);
        self.protected_paths.get(&key)
    }

    fn is_protected_path(&self, path: VfsPathRef<'_>) -> bool {
        self.canonical_protected_path(path).is_some()
    }

    fn synthetic_dir_meta(&self, path: VfsPathRef<'_>) -> NodeMeta {
        let key = if path.is_root() {
            NodeKey::ROOT
        } else {
            self.seed.derive_bytes(path.as_str().as_bytes())
        };
        NodeMeta {
            key,
            canonical_name: Arc::from(path.file_name().unwrap_or("")),
            kind: NodeKind::Tree,
            timestamps: Timestamps::default(),
            readonly_attr: false,
            attrs: None,
        }
    }

    /// Returns direct child names under `dir_path` introduced by nested mountpoints or virtual ancestors.
    fn direct_child_mounts(
        &self,
        dir_path: VfsPathRef<'_>,
    ) -> BTreeMap<String, (Arc<str>, Option<MountEntry>)> {
        let mut out: BTreeMap<String, (Arc<str>, Option<MountEntry>)> = BTreeMap::new();
        for m in self.mounts.iter() {
            let Some(rel) = strip_prefix_folded(m.prefix.as_ref(), dir_path, self.fold_case) else {
                continue;
            };
            if rel.is_root() {
                continue;
            }
            let mut segs = rel.segments();
            let Some(first) = segs.next() else { continue };
            let child_name: Arc<str> = Arc::from(first);
            let k = norm_key(first, self.fold_case);
            if segs.next().is_none() {
                // Direct mountpoint child
                out.insert(k, (child_name, Some(m.clone())));
            } else {
                // Virtual intermediate ancestor directory
                out.entry(k).or_insert((child_name, None));
            }
        }
        out
    }
}

fn scope_meta(mut meta: NodeMeta, tag: u64, override_name: Option<Arc<str>>) -> NodeMeta {
    meta.key = meta.key.derive(tag);
    if let Some(name) = override_name {
        meta.canonical_name = name;
    }
    meta
}

impl FsNode for CombineNode {
    fn capabilities(&self) -> Capabilities {
        self.caps
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if let Some((mount, rel)) = self.resolve_mount(path) {
            let tag = mount.scope_tag;
            let mount_name = if rel.is_root() {
                Some(Arc::from(mount.prefix.as_ref().file_name().unwrap_or("")))
            } else {
                None
            };
            return mount
                .node
                .lookup(ctx, rel)
                .map(move |res| res.map(|m| scope_meta(m, tag, mount_name)));
        }
        if let Some(canonical) = self.canonical_protected_path(path) {
            return MaybeAsync::ready(Ok(self.synthetic_dir_meta(canonical.as_ref())));
        }
        MaybeAsync::ready(Err(VfsError::not_found(format!("path not found: {path}"))))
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

        let child_mounts = self.direct_child_mounts(path);

        // Pure virtual ancestor (no backing mount at `path` itself)
        let Some((mount, rel)) = self.resolve_mount(path) else {
            let Some(canonical_dir) = self.canonical_protected_path(path) else {
                return MaybeAsync::ready(Err(VfsError::not_found(format!(
                    "directory not found: {path}"
                ))));
            };
            return list_overlay_children(
                self,
                ctx,
                canonical_dir.as_ref(),
                child_mounts,
                limit,
                None,
            );
        };

        // Never push `limit` past child mount shadowing.
        let upstream_limit = if child_mounts.is_empty() { limit } else { None };
        let tag = mount.scope_tag;
        let base_fut = mount.node.list(ctx, rel, upstream_limit).map(move |res| {
            res.map(|v| v.into_iter().map(|m| scope_meta(m, tag, None)).collect::<Vec<_>>())
        });

        if child_mounts.is_empty() {
            return base_fut;
        }

        let this = self.clone();
        let ctx_owned = ctx.clone();
        let owned_path = path.to_owned_path();
        base_fut.and_then(move |base_res| match base_res {
            Err(e) => MaybeAsync::ready(Err(e)),
            Ok(base_entries) => list_overlay_children(
                &this,
                &ctx_owned,
                owned_path.as_ref(),
                child_mounts,
                limit,
                Some(base_entries),
            ),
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
        if let Some((mount, rel)) = self.resolve_mount(path) {
            let tag = mount.scope_tag;
            let mount_name = if rel.is_root() {
                Some(Arc::from(mount.prefix.as_ref().file_name().unwrap_or("")))
            } else {
                None
            };
            return mount
                .node
                .open_read(ctx, rel)
                .map(move |res| res.map(|(m, out)| (scope_meta(m, tag, mount_name), out)));
        }
        if self.is_protected_path(path) {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::IsADirectory,
                format!("cannot open_read virtual directory: {path}"),
            )));
        }
        MaybeAsync::ready(Err(VfsError::not_found(format!("path not found: {path}"))))
    }

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        let mut writable = self
            .mounts
            .iter()
            .filter(|m| m.node.capabilities().mutability != Mutability::ReadOnly);
        let (all_ro, first, second) = match (writable.next(), writable.next()) {
            (Some(a), b) => (false, a, b),
            (None, _) => {
                let mut all = self.mounts.iter();
                let Some(a) = all.next() else {
                    return MaybeAsync::ready(None);
                };
                (true, a, all.next())
            }
        };

        if second.is_none() {
            let fut = first.node.volume_space_hint(ctx);
            return if all_ro {
                fut.map(|opt| opt.map(VolumeSpace::as_read_only))
            } else {
                fut
            };
        }

        let nodes: Vec<Arc<dyn FsNode>> = self
            .mounts
            .iter()
            .filter(|m| all_ro || m.node.capabilities().mutability != Mutability::ReadOnly)
            .map(|m| Arc::clone(&m.node))
            .collect();
        let ctx = ctx.clone();
        MaybeAsync::pending(async move {
            let mut best: Option<VolumeSpace> = None;
            for node in nodes {
                if let Some(raw) = node.volume_space_hint(&ctx).await {
                    let s = if all_ro { raw.as_read_only() } else { raw };
                    if best.is_none_or(|b| {
                        (s.available_bytes, s.total_bytes) > (b.available_bytes, b.total_bytes)
                    }) {
                        best = Some(s);
                    }
                }
            }
            best
        })
    }

    fn open_mutable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        disposition: CreateDisposition,
        read_access: bool,
    ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if self.is_protected_path(path) {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::IsADirectory,
                format!("cannot open_mutable protected mountpoint/ancestor: {path}"),
            )));
        }
        let Some((mount, rel)) = self.resolve_mount(path) else {
            return MaybeAsync::ready(Err(VfsError::read_only(
                "cannot create file inside virtual combine root",
            )));
        };
        let tag = mount.scope_tag;
        mount
            .node
            .open_mutable(ctx, rel, disposition, read_access)
            .map(move |res| res.map(|(m, h)| (scope_meta(m, tag, None), h)))
    }

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if self.is_protected_path(path) {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::AlreadyExists,
                format!("mountpoint or virtual ancestor already exists: {path}"),
            )));
        }
        let Some((mount, rel)) = self.resolve_mount(path) else {
            return MaybeAsync::ready(Err(VfsError::read_only(
                "cannot create_dir in virtual combine namespace",
            )));
        };
        let tag = mount.scope_tag;
        mount
            .node
            .create_dir(ctx, rel)
            .map(move |res| res.map(|m| scope_meta(m, tag, None)))
    }

    fn check_deletable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if self.is_protected_path(path) {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::Busy,
                format!("cannot delete active mountpoint or ancestor: {path}"),
            )));
        }
        let Some((mount, rel)) = self.resolve_mount(path) else {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("path not found: {path}"))));
        };
        mount.node.check_deletable(ctx, rel, kind)
    }

    fn delete(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if self.is_protected_path(path) {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::Busy,
                format!("cannot delete active mountpoint or ancestor: {path}"),
            )));
        }
        let Some((mount, rel)) = self.resolve_mount(path) else {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("path not found: {path}"))));
        };
        mount.node.delete(ctx, rel, kind)
    }

    fn rename(
        &self,
        ctx: &IoCtx,
        from: VfsPathRef<'_>,
        to: VfsPathRef<'_>,
        replace_if_exists: bool,
    ) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if self.is_protected_path(from) || self.is_protected_path(to) {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::Busy,
                "cannot rename active mountpoint or ancestor",
            )));
        }
        let Some((m_from, rel_from)) = self.resolve_mount(from) else {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("not found: {from}"))));
        };
        let Some((m_to, rel_to)) = self.resolve_mount(to) else {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::CrossDevice,
                "cannot rename across combine mount branches",
            )));
        };
        if m_from.prefix != m_to.prefix {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::CrossDevice,
                "cannot rename across different combine mount branches",
            )));
        }
        m_from.node.rename(ctx, rel_from, rel_to, replace_if_exists)
    }

    fn set_basic_attrs(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        patch: BasicAttrPatch,
    ) -> MaybeAsync<VfsResult<()>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if self.is_protected_path(path) {
            return MaybeAsync::ready(Err(VfsError::read_only(
                "cannot modify virtual ancestor attributes",
            )));
        }
        let Some((mount, rel)) = self.resolve_mount(path) else {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("not found: {path}"))));
        };
        mount.node.set_basic_attrs(ctx, rel, patch)
    }
}

struct OverlayChildCursor {
    owned_dir: VfsPath,
    child_items: Vec<(Arc<str>, Option<MountEntry>)>,
    idx: usize,
    resolved: Vec<NodeMeta>,
}

impl OverlayChildCursor {
    fn new(
        owned_dir: VfsPath,
        child_mounts: BTreeMap<String, (Arc<str>, Option<MountEntry>)>,
    ) -> Self {
        let child_items: Vec<_> = child_mounts.into_values().collect();
        let cap = child_items.len();
        Self {
            owned_dir,
            child_items,
            idx: 0,
            resolved: Vec::with_capacity(cap),
        }
    }

    /// Emits consecutive synthetic directories inline; returns the next mounted child to lookup.
    fn next_mount(&mut self, combine: &CombineNode) -> Option<(Arc<str>, MountEntry)> {
        while self.idx < self.child_items.len() {
            let (name, maybe_mount) = &self.child_items[self.idx];
            self.idx += 1;
            match maybe_mount {
                None => {
                    let child_path = self
                        .owned_dir
                        .join_segment(name)
                        .expect("valid mount segment");
                    self.resolved
                        .push(combine.synthetic_dir_meta(child_path.as_ref()));
                }
                Some(m) => return Some((Arc::clone(name), m.clone())),
            }
        }
        None
    }

    fn record_mount_lookup(&mut self, name: Arc<str>, scope_tag: u64, res: VfsResult<NodeMeta>) {
        if let Ok(meta) = res {
            self.resolved.push(scope_meta(meta, scope_tag, Some(name)));
        }
    }
}

fn list_overlay_children(
    combine: &CombineNode,
    ctx: &IoCtx,
    dir_path: VfsPathRef<'_>,
    child_mounts: BTreeMap<String, (Arc<str>, Option<MountEntry>)>,
    limit: Option<usize>,
    base_entries: Option<Vec<NodeMeta>>,
) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
    let cap = limit.unwrap_or(usize::MAX);
    let fold_case = combine.fold_case;
    let mut cursor = OverlayChildCursor::new(dir_path.to_owned_path(), child_mounts);

    while let Some((name, mount)) = cursor.next_mount(combine) {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        match mount.node.lookup(ctx, VfsPathRef::ROOT).try_into_ready() {
            Ok(res) => cursor.record_mount_lookup(name, mount.scope_tag, res),
            Err(first_fut) => {
                let combine = combine.clone();
                let ctx = ctx.clone();
                return MaybeAsync::pending(async move {
                    cursor.record_mount_lookup(name, mount.scope_tag, first_fut.await);
                    while let Some((cname, cmount)) = cursor.next_mount(&combine) {
                        ctx.cancel.check()?;
                        let res = cmount.node.lookup(&ctx, VfsPathRef::ROOT).await;
                        cursor.record_mount_lookup(cname, cmount.scope_tag, res);
                    }
                    Ok(merge_dir_entries(base_entries, cursor.resolved, cap, fold_case))
                });
            }
        }
    }

    MaybeAsync::ready(Ok(merge_dir_entries(
        base_entries,
        cursor.resolved,
        cap,
        fold_case,
    )))
}

fn merge_dir_entries(
    base: Option<Vec<NodeMeta>>,
    child_mounts: Vec<NodeMeta>,
    limit: usize,
    fold_case: bool,
) -> Vec<NodeMeta> {
    let mut map: BTreeMap<String, NodeMeta> = BTreeMap::new();
    if let Some(v) = base {
        for m in v {
            map.insert(norm_key(&m.canonical_name, fold_case), m);
        }
    }
    for m in child_mounts {
        map.insert(norm_key(&m.canonical_name, fold_case), m);
    }
    map.into_values().take(limit).collect()
}
