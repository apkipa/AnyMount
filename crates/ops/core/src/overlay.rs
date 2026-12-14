use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anymount_core::{
    BasicAttrPatch, BlobExecutor, BlobPlan, Capabilities, CaseSemantics, CreateDisposition,
    DeleteKind, FsNode, IoCtx, MaybeAsync, Mutability, MutableBlobHandle, NodeKey, NodeMeta,
    VfsError, VfsErrorKind, VfsPath, VfsPathRef, VfsResult, VolumeSpace,
};
use async_lock::Mutex as AsyncMutex;
use parking_lot::RwLock;

const STAGE_DIR_NAME: &str = ".anymount-stage";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(rename_all = "snake_case"))]
pub enum WhiteoutMode {
    None,
    #[default]
    Memory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(rename_all = "snake_case"))]
pub enum CasePolicy {
    #[default]
    Shadow,
    Passthrough,
}

#[derive(Debug, Default)]
struct OverlayTables {
    /// Folded (if case-insensitive) or canonical keys of whiteout paths.
    whiteouts: BTreeSet<String>,
    /// Folded/canonical keys of opaque directories (lower contents below these dirs are hidden).
    opaque_dirs: BTreeSet<String>,
    /// Original lower `NodeKey` preserved across Copy-Up to avoid inode drift.
    origin_keys: HashMap<String, NodeKey>,
}

/// Shared overlay state hosted in `StatefulRegistry` across hot reloads and multi-Sink bindings.
pub struct OverlayState {
    tables: RwLock<OverlayTables>,
    commit_lock: AsyncMutex<()>,
    stage_seq: AtomicU64,
}

impl fmt::Debug for OverlayState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let t = self.tables.read();
        f.debug_struct("OverlayState")
            .field("whiteouts", &t.whiteouts.len())
            .field("opaque_dirs", &t.opaque_dirs.len())
            .field("origin_keys", &t.origin_keys.len())
            .finish()
    }
}

impl OverlayState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            tables: RwLock::new(OverlayTables::default()),
            commit_lock: AsyncMutex::new(()),
            stage_seq: AtomicU64::new(1),
        })
    }

    fn next_stage_id(&self) -> u64 {
        self.stage_seq.fetch_add(1, Ordering::Relaxed)
    }

    fn is_whiteout_or_ancestor_whiteout(&self, key_fn: impl Fn(&str) -> String, path: VfsPathRef<'_>) -> bool {
        let g = self.tables.read();
        if g.whiteouts.is_empty() {
            return false;
        }
        for anc in path.ancestors_top_down() {
            if g.whiteouts.contains(&key_fn(anc.as_str())) {
                return true;
            }
        }
        g.whiteouts.contains(&key_fn(path.as_str()))
    }

    fn is_lower_blocked_by_opaque_or_whiteout(
        &self,
        key_fn: impl Fn(&str) -> String,
        path: VfsPathRef<'_>,
    ) -> bool {
        let g = self.tables.read();
        if g.whiteouts.is_empty() && g.opaque_dirs.is_empty() {
            return false;
        }
        for anc in path.ancestors_top_down() {
            let k = key_fn(anc.as_str());
            if g.whiteouts.contains(&k) || g.opaque_dirs.contains(&k) {
                return true;
            }
        }
        let self_k = key_fn(path.as_str());
        g.whiteouts.contains(&self_k) || g.opaque_dirs.contains(&self_k)
    }

    fn is_dir_opaque(&self, key_fn: impl Fn(&str) -> String, path: VfsPathRef<'_>) -> bool {
        let g = self.tables.read();
        if g.opaque_dirs.is_empty() {
            return false;
        }
        for anc in path.ancestors_top_down() {
            if g.opaque_dirs.contains(&key_fn(anc.as_str())) {
                return true;
            }
        }
        g.opaque_dirs.contains(&key_fn(path.as_str()))
    }

    fn origin_key(&self, key: &str) -> Option<NodeKey> {
        self.tables.read().origin_keys.get(key).copied()
    }

    fn record_whiteout(&self, norm_path: String) {
        let mut g = self.tables.write();
        // Clean descendant whiteouts/opaque entries atomically when whiteouting a directory.
        let prefix = format!("{norm_path}/");
        g.whiteouts.retain(|p| !p.starts_with(&prefix));
        g.opaque_dirs.retain(|p| !p.starts_with(&prefix));
        g.origin_keys.retain(|p, _| p != &norm_path && !p.starts_with(&prefix));
        g.whiteouts.insert(norm_path);
    }

    fn clear_whiteout_and_set_opaque(&self, norm_path: String, make_opaque: bool) {
        let mut g = self.tables.write();
        g.whiteouts.remove(&norm_path);
        if make_opaque {
            let prefix = format!("{norm_path}/");
            g.whiteouts.retain(|p| !p.starts_with(&prefix));
            g.opaque_dirs.retain(|p| !p.starts_with(&prefix));
            g.opaque_dirs.insert(norm_path);
        }
    }

    fn record_copy_up_commit(&self, norm_path: String, origin_key: Option<NodeKey>) {
        let mut g = self.tables.write();
        g.whiteouts.remove(&norm_path);
        if let Some(k) = origin_key {
            g.origin_keys.insert(norm_path, k);
        }
    }
}

/// Unified multi-layer union & CoW Overlay operator (`layers: Vec<Arc<dyn FsNode>>` + optional `upper`).
#[derive(Clone)]
pub struct OverlayNode {
    layers: Arc<[Arc<dyn FsNode>]>,
    upper: Option<Arc<dyn FsNode>>,
    state: Arc<OverlayState>,
    whiteout: WhiteoutMode,
    fold_case: bool,
    scope_tag: u64,
    caps: Capabilities,
}

impl fmt::Debug for OverlayNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OverlayNode")
            .field("layer_count", &self.layers.len())
            .field("has_upper", &self.upper.is_some())
            .field("whiteout", &self.whiteout)
            .field("fold_case", &self.fold_case)
            .finish()
    }
}

impl OverlayNode {
    pub fn try_new(
        layers: Vec<Arc<dyn FsNode>>,
        upper: Option<Arc<dyn FsNode>>,
        state: Arc<OverlayState>,
        whiteout: WhiteoutMode,
        case_policy: CasePolicy,
        scope_tag: u64,
    ) -> VfsResult<Self> {
        if let Some(u) = &upper
            && u.capabilities().mutability == Mutability::ReadOnly
        {
            return Err(VfsError::read_only(
                "overlay upper node must be writable",
            ));
        }

        let upper_ci = upper
            .as_ref()
            .is_some_and(|u| u.capabilities().case_semantics == CaseSemantics::CaseInsensitive);
        let any_lower_cs = layers
            .iter()
            .any(|l| l.capabilities().case_semantics != CaseSemantics::CaseInsensitive);
        let fold_case = upper_ci || (case_policy == CasePolicy::Shadow && !any_lower_cs);

        let case_semantics = if fold_case {
            CaseSemantics::CaseInsensitive
        } else if upper.is_none() && layers.len() == 1 {
            layers[0].capabilities().case_semantics
        } else {
            CaseSemantics::CaseSensitive
        };

        let caps = Capabilities {
            mutability: if upper.is_some() {
                Mutability::Writable
            } else {
                Mutability::ReadOnly
            },
            case_semantics,
        };

        Ok(Self {
            layers: Arc::from(layers),
            upper,
            state,
            whiteout,
            fold_case,
            scope_tag,
            caps,
        })
    }

    fn norm_key(&self, s: &str) -> String {
        if self.fold_case {
            s.to_lowercase()
        } else {
            s.to_string()
        }
    }

    fn is_hidden_stage_path(path: VfsPathRef<'_>) -> bool {
        path.segments().next() == Some(STAGE_DIR_NAME)
    }

    fn decorate_meta(&self, path: VfsPathRef<'_>, mut meta: NodeMeta, from_upper: bool) -> NodeMeta {
        let norm = self.norm_key(path.as_str());
        if from_upper && let Some(origin) = self.state.origin_key(&norm) {
            meta.key = origin;
        } else {
            meta.key = meta.key.derive(self.scope_tag);
        }
        meta
    }

    /// Checks whether any ancestor of `path` is a Blob (file-over-dir truncation) on `node`.
    async fn ancestor_is_blob(node: &dyn FsNode, ctx: &IoCtx, path: VfsPathRef<'_>) -> bool {
        for anc in path.ancestors_top_down() {
            if let Ok(m) = node.lookup(ctx, anc).await
                && m.is_blob()
            {
                return true;
            }
        }
        false
    }

    fn ancestor_is_blob_sync_fast(node: &dyn FsNode, ctx: &IoCtx, path: VfsPathRef<'_>) -> Option<bool> {
        for anc in path.ancestors_top_down() {
            match node.lookup(ctx, anc).try_into_ready() {
                Ok(Ok(m)) if m.is_blob() => return Some(true),
                Ok(_) => {}
                Err(_) => return None, // Async layer -> caller runs async path
            }
        }
        Some(false)
    }
}

async fn lookup_overlay_async(
    this: OverlayNode,
    ctx: IoCtx,
    path: VfsPath,
) -> VfsResult<NodeMeta> {
    ctx.cancel.check()?;
    if OverlayNode::is_hidden_stage_path(path.as_ref()) {
        return Err(VfsError::not_found("not found"));
    }
    if this.whiteout == WhiteoutMode::Memory
        && this
            .state
            .is_whiteout_or_ancestor_whiteout(|s| this.norm_key(s), path.as_ref())
    {
        return Err(VfsError::not_found(format!("whiteout: {path}")));
    }

    // 1. Check upper first
    if let Some(upper) = &this.upper {
        if OverlayNode::ancestor_is_blob(upper.as_ref(), &ctx, path.as_ref()).await {
            return Err(VfsError::not_found(format!(
                "ancestor occluded by file in upper: {path}"
            )));
        }
        match upper.lookup(&ctx, path.as_ref()).await {
            Ok(meta) => return Ok(this.decorate_meta(path.as_ref(), meta, true)),
            Err(e) if e.kind() == VfsErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }

    // 2. Check opaque/whiteout blocking lower layers
    if !path.is_root()
        && this.whiteout == WhiteoutMode::Memory
        && this
            .state
            .is_lower_blocked_by_opaque_or_whiteout(|s| this.norm_key(s), path.as_ref())
    {
        return Err(VfsError::not_found(format!(
            "lower occluded by opaque/whiteout: {path}"
        )));
    }

    // 3. Walk lower layers high -> low, truncating if any higher layer has a Blob at an ancestor!
    for layer in this.layers.iter() {
        ctx.cancel.check()?;
        if OverlayNode::ancestor_is_blob(layer.as_ref(), &ctx, path.as_ref()).await {
            return Err(VfsError::not_found(format!(
                "ancestor occluded by file in higher layer: {path}"
            )));
        }
        match layer.lookup(&ctx, path.as_ref()).await {
            Ok(meta) => return Ok(this.decorate_meta(path.as_ref(), meta, false)),
            Err(e) if e.kind() == VfsErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }

    Err(VfsError::not_found(format!("path not found: {path}")))
}

async fn open_read_overlay_async(
    this: OverlayNode,
    ctx: IoCtx,
    path: VfsPath,
) -> VfsResult<(NodeMeta, BlobPlan)> {
    ctx.cancel.check()?;
    if OverlayNode::is_hidden_stage_path(path.as_ref()) {
        return Err(VfsError::not_found("not found"));
    }
    if this.whiteout == WhiteoutMode::Memory
        && this
            .state
            .is_whiteout_or_ancestor_whiteout(|s| this.norm_key(s), path.as_ref())
    {
        return Err(VfsError::not_found(format!("whiteout: {path}")));
    }

    if let Some(upper) = &this.upper {
        if OverlayNode::ancestor_is_blob(upper.as_ref(), &ctx, path.as_ref()).await {
            return Err(VfsError::not_found("ancestor occluded by file in upper"));
        }
        match upper.open_read(&ctx, path.as_ref()).await {
            Ok((meta, out)) => return Ok((this.decorate_meta(path.as_ref(), meta, true), out)),
            Err(e) if e.kind() == VfsErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }

    if this.whiteout == WhiteoutMode::Memory
        && this
            .state
            .is_lower_blocked_by_opaque_or_whiteout(|s| this.norm_key(s), path.as_ref())
    {
        return Err(VfsError::not_found("lower occluded"));
    }

    for layer in this.layers.iter() {
        ctx.cancel.check()?;
        if OverlayNode::ancestor_is_blob(layer.as_ref(), &ctx, path.as_ref()).await {
            return Err(VfsError::not_found("ancestor occluded by file"));
        }
        match layer.open_read(&ctx, path.as_ref()).await {
            Ok((meta, plan)) => {
                return Ok((this.decorate_meta(path.as_ref(), meta, false), plan));
            }
            Err(e) if e.kind() == VfsErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }

    Err(VfsError::not_found(format!("path not found: {path}")))
}

async fn list_overlay_async(
    this: OverlayNode,
    ctx: IoCtx,
    path: VfsPath,
    limit: Option<usize>,
) -> VfsResult<Vec<NodeMeta>> {
    ctx.cancel.check()?;
    if OverlayNode::is_hidden_stage_path(path.as_ref()) {
        return Err(VfsError::not_found("not found"));
    }
    if this.whiteout == WhiteoutMode::Memory
        && this
            .state
            .is_whiteout_or_ancestor_whiteout(|s| this.norm_key(s), path.as_ref())
    {
        return Err(VfsError::not_found("whiteout"));
    }

    let cap = limit.unwrap_or(usize::MAX);
    let mut found_dir = false;
    let mut merged: BTreeMap<String, NodeMeta> = BTreeMap::new();

    let mut merge_layer = |mut entries: Vec<NodeMeta>, from_upper: bool| {
        // Deterministic order within layer: sort by UTF-8 byte order before case-fold shadow!
        entries.sort_by(|a, b| a.canonical_name.cmp(&b.canonical_name));
        for m in entries {
            if path.is_root() && m.canonical_name.as_ref() == STAGE_DIR_NAME {
                continue;
            }
            let child_path = match path.join_segment(&m.canonical_name) {
                Ok(p) => p,
                Err(_) => continue,
            };
            if !from_upper
                && this.whiteout == WhiteoutMode::Memory
                && this
                    .state
                    .is_whiteout_or_ancestor_whiteout(|s| this.norm_key(s), child_path.as_ref())
            {
                continue;
            }
            let dedup_key = this.norm_key(&m.canonical_name);
            let m = this.decorate_meta(child_path.as_ref(), m, from_upper);
            merged.entry(dedup_key).or_insert(m);
        }
    };

    // Never push `limit` to individual layers!
    if let Some(upper) = &this.upper {
        if OverlayNode::ancestor_is_blob(upper.as_ref(), &ctx, path.as_ref()).await {
            return Err(VfsError::not_found("ancestor occluded"));
        }
        match upper.list(&ctx, path.as_ref(), None).await {
            Ok(entries) => {
                found_dir = true;
                merge_layer(entries, true);
            }
            Err(e) if e.kind() == VfsErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }

    let stop_lower = !path.is_root()
        && this.whiteout == WhiteoutMode::Memory
        && this
            .state
            .is_dir_opaque(|s| this.norm_key(s), path.as_ref());

    if !stop_lower {
        for layer in this.layers.iter() {
            ctx.cancel.check()?;
            if OverlayNode::ancestor_is_blob(layer.as_ref(), &ctx, path.as_ref()).await {
                break;
            }
            match layer.list(&ctx, path.as_ref(), None).await {
                Ok(entries) => {
                    found_dir = true;
                    merge_layer(entries, false);
                }
                Err(e) if e.kind() == VfsErrorKind::NotFound => {}
                Err(e) if e.kind() == VfsErrorKind::NotADirectory => {
                    if !found_dir {
                        return Err(e);
                    }
                    break;
                }
                Err(e) => return Err(e),
            }
        }
    }

    if !found_dir {
        return Err(VfsError::not_found(format!("directory not found: {path}")));
    }

    Ok(merged.into_values().take(cap).collect())
}

async fn verify_parent_dir_exists(
    this: &OverlayNode,
    ctx: &IoCtx,
    path: VfsPathRef<'_>,
) -> VfsResult<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.is_root() {
        return Ok(());
    }
    match lookup_overlay_async(this.clone(), ctx.clone(), parent.to_owned_path()).await {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(VfsError::new(
            VfsErrorKind::NotADirectory,
            format!("parent is not a directory: {parent}"),
        )),
        Err(e) if e.kind() == VfsErrorKind::NotFound => Err(VfsError::new(
            VfsErrorKind::ParentNotFound,
            format!("parent directory not found: {parent}"),
        )),
        Err(e) => Err(e),
    }
}

async fn ensure_upper_parents(
    upper: &dyn FsNode,
    ctx: &IoCtx,
    path: VfsPathRef<'_>,
) -> VfsResult<()> {
    for anc in path.ancestors_top_down() {
        match upper.create_dir(ctx, anc).await {
            Ok(_) => {}
            Err(e) if e.kind() == VfsErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl FsNode for OverlayNode {
    fn capabilities(&self) -> Capabilities {
        self.caps
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if Self::is_hidden_stage_path(path) {
            return MaybeAsync::ready(Err(VfsError::not_found("not found")));
        }
        if self.whiteout == WhiteoutMode::Memory
            && self
                .state
                .is_whiteout_or_ancestor_whiteout(|s| self.norm_key(s), path)
        {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("whiteout: {path}"))));
        }

        // Sync fast-path (0 Box::pin when all touched layers are Sync!).
        if let Some(upper) = &self.upper {
            match Self::ancestor_is_blob_sync_fast(upper.as_ref(), ctx, path) {
                Some(true) => return MaybeAsync::ready(Err(VfsError::not_found("ancestor occluded"))),
                Some(false) => match upper.lookup(ctx, path).try_into_ready() {
                    Ok(Ok(m)) => return MaybeAsync::ready(Ok(self.decorate_meta(path, m, true))),
                    Ok(Err(e)) if e.kind() == VfsErrorKind::NotFound => {}
                    Ok(Err(e)) => return MaybeAsync::ready(Err(e)),
                    Err(_) => {
                        return MaybeAsync::pending(lookup_overlay_async(
                            self.clone(),
                            ctx.clone(),
                            path.to_owned_path(),
                        ));
                    }
                },
                None => {
                    return MaybeAsync::pending(lookup_overlay_async(
                        self.clone(),
                        ctx.clone(),
                        path.to_owned_path(),
                    ));
                }
            }
        }

        if !path.is_root()
            && self.whiteout == WhiteoutMode::Memory
            && self
                .state
                .is_lower_blocked_by_opaque_or_whiteout(|s| self.norm_key(s), path)
        {
            return MaybeAsync::ready(Err(VfsError::not_found("lower occluded")));
        }

        for layer in self.layers.iter() {
            match Self::ancestor_is_blob_sync_fast(layer.as_ref(), ctx, path) {
                Some(true) => return MaybeAsync::ready(Err(VfsError::not_found("ancestor occluded"))),
                Some(false) => match layer.lookup(ctx, path).try_into_ready() {
                    Ok(Ok(m)) => return MaybeAsync::ready(Ok(self.decorate_meta(path, m, false))),
                    Ok(Err(e)) if e.kind() == VfsErrorKind::NotFound => {}
                    Ok(Err(e)) => return MaybeAsync::ready(Err(e)),
                    Err(_) => {
                        return MaybeAsync::pending(lookup_overlay_async(
                            self.clone(),
                            ctx.clone(),
                            path.to_owned_path(),
                        ));
                    }
                },
                None => {
                    return MaybeAsync::pending(lookup_overlay_async(
                        self.clone(),
                        ctx.clone(),
                        path.to_owned_path(),
                    ));
                }
            }
        }

        MaybeAsync::ready(Err(VfsError::not_found(format!("path not found: {path}"))))
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        MaybeAsync::pending(list_overlay_async(
            self.clone(),
            ctx.clone(),
            path.to_owned_path(),
            limit,
        ))
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if Self::is_hidden_stage_path(path) {
            return MaybeAsync::ready(Err(VfsError::not_found("not found")));
        }
        if self.whiteout == WhiteoutMode::Memory
            && self
                .state
                .is_whiteout_or_ancestor_whiteout(|s| self.norm_key(s), path)
        {
            return MaybeAsync::ready(Err(VfsError::not_found("whiteout")));
        }

        // Sync fast-path for single upper / single lower hit (0 Box::pin on sync sinks!).
        if let Some(upper) = &self.upper {
            match Self::ancestor_is_blob_sync_fast(upper.as_ref(), ctx, path) {
                Some(true) => {
                    return MaybeAsync::ready(Err(VfsError::not_found("ancestor occluded")));
                }
                Some(false) => match upper.open_read(ctx, path).try_into_ready() {
                    Ok(Ok((m, out))) => {
                        return MaybeAsync::ready(Ok((self.decorate_meta(path, m, true), out)));
                    }
                    Ok(Err(e)) if e.kind() == VfsErrorKind::NotFound => {}
                    Ok(Err(e)) => return MaybeAsync::ready(Err(e)),
                    Err(_) => {
                        return MaybeAsync::pending(open_read_overlay_async(
                            self.clone(),
                            ctx.clone(),
                            path.to_owned_path(),
                        ));
                    }
                },
                None => {
                    return MaybeAsync::pending(open_read_overlay_async(
                        self.clone(),
                        ctx.clone(),
                        path.to_owned_path(),
                    ));
                }
            }
        }

        if self.whiteout == WhiteoutMode::Memory
            && self
                .state
                .is_lower_blocked_by_opaque_or_whiteout(|s| self.norm_key(s), path)
        {
            return MaybeAsync::ready(Err(VfsError::not_found("lower occluded")));
        }

        for layer in self.layers.iter() {
            match Self::ancestor_is_blob_sync_fast(layer.as_ref(), ctx, path) {
                Some(true) => {
                    return MaybeAsync::ready(Err(VfsError::not_found("ancestor occluded")));
                }
                Some(false) => match layer.open_read(ctx, path).try_into_ready() {
                    Ok(Ok((m, plan))) => {
                        return MaybeAsync::ready(Ok((self.decorate_meta(path, m, false), plan)));
                    }
                    Ok(Err(e)) if e.kind() == VfsErrorKind::NotFound => {}
                    Ok(Err(e)) => return MaybeAsync::ready(Err(e)),
                    Err(_) => {
                        return MaybeAsync::pending(open_read_overlay_async(
                            self.clone(),
                            ctx.clone(),
                            path.to_owned_path(),
                        ));
                    }
                },
                None => {
                    return MaybeAsync::pending(open_read_overlay_async(
                        self.clone(),
                        ctx.clone(),
                        path.to_owned_path(),
                    ));
                }
            }
        }

        MaybeAsync::ready(Err(VfsError::not_found(format!("path not found: {path}"))))
    }

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        match &self.upper {
            Some(u) => u.volume_space_hint(ctx),
            None => MaybeAsync::ready(None),
        }
    }

    fn open_mutable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        disposition: CreateDisposition,
        read_access: bool,
    ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)>> {
        let Some(upper) = self.upper.clone() else {
            return MaybeAsync::ready(Err(VfsError::read_only("overlay has no upper layer")));
        };
        if Self::is_hidden_stage_path(path) {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::PermissionDenied,
                "cannot access internal overlay staging directory",
            )));
        }
        let this = self.clone();
        let ctx = ctx.clone();
        let path = path.to_owned_path();

        MaybeAsync::pending(async move {
            let norm = this.norm_key(path.as_ref().as_str());

            // Fast check if file already exists in upper (no Copy-Up needed!).
            let upper_exists = match upper.lookup(&ctx, path.as_ref()).await {
                Ok(m) => {
                    if m.is_dir() {
                        return Err(VfsError::new(
                            VfsErrorKind::IsADirectory,
                            format!("path is a directory: {path}"),
                        ));
                    }
                    true
                }
                Err(e) if e.kind() == VfsErrorKind::NotFound => false,
                Err(e) => return Err(e),
            };

            if upper_exists {
                let (m, h) = upper
                    .open_mutable(&ctx, path.as_ref(), disposition, read_access)
                    .await?;
                return Ok((this.decorate_meta(path.as_ref(), m, true), h));
            }

            // Does it exist in lower (and not whiteout/opaque)?
            let lower_open = open_read_overlay_async(this.clone(), ctx.clone(), path.clone()).await;
            let lower_found = match lower_open {
                Ok(v) => Some(v),
                Err(e) if e.kind() == VfsErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };

            match (lower_found, disposition) {
                (Some(_), CreateDisposition::CreateNew) => Err(VfsError::new(
                    VfsErrorKind::AlreadyExists,
                    format!("file exists in lower layer: {path}"),
                )),
                (None, CreateDisposition::OpenExisting | CreateDisposition::TruncateExisting) => {
                    Err(VfsError::not_found(format!("file not found: {path}")))
                }
                (found, CreateDisposition::TruncateExisting | CreateDisposition::CreateOrTruncate)
                | (found @ None, _) => {
                    // Truncate / brand-new file: skip reading lower completely,
                    // but verify parent directory exists in overlay view before materializing in upper!
                    let origin_key = found.as_ref().map(|(m, _)| m.key);
                    let _guard = this.state.commit_lock.lock().await;
                    verify_parent_dir_exists(&this, &ctx, path.as_ref()).await?;
                    ensure_upper_parents(upper.as_ref(), &ctx, path.as_ref()).await?;
                    let (m, h) = upper
                        .open_mutable(
                            &ctx,
                            path.as_ref(),
                            CreateDisposition::CreateOrTruncate,
                            read_access,
                        )
                        .await?;
                    this.state.record_copy_up_commit(norm, origin_key);
                    Ok((this.decorate_meta(path.as_ref(), m, true), h))
                }
                (Some((lower_meta, lower_plan)), CreateDisposition::OpenExisting | CreateDisposition::OpenOrCreate) => {
                    // Full lockless staging Copy-Up + Stage 2 write-lock 3-point re-validation!
                    let origin_key = lower_meta.key;
                    let stage_dir = VfsPath::parse_posix(STAGE_DIR_NAME)?;
                    let stage_file = stage_dir
                        .join_segment(&format!("cu_{}", this.state.next_stage_id()))?;

                    // Ensure hidden staging dir exists (unlocked)
                    match upper.create_dir(&ctx, stage_dir.as_ref()).await {
                        Ok(_) => {}
                        Err(e) if e.kind() == VfsErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e),
                    }

                    let (_, stage_handle) = upper
                        .open_mutable(
                            &ctx,
                            stage_file.as_ref(),
                            CreateDisposition::CreateNew,
                            false,
                        )
                        .await?;

                    // Stage 1: LOCKLESS data copy from lower -> upper/.anymount-stage/<id>
                    let copy_res: VfsResult<()> = async {
                        BlobExecutor::copy_to_mutable(&lower_plan, stage_handle.as_ref(), &ctx)
                            .await?;
                        stage_handle.flush(&ctx).await
                    }
                    .await;
                    drop(stage_handle);

                    if let Err(e) = copy_res {
                        let _ = upper.delete(&ctx, stage_file.as_ref(), DeleteKind::FileOnly).await;
                        return Err(e);
                    }

                    // Stage 2: Acquire commit lock and run 3-point re-validation!
                    let _guard = this.state.commit_lock.lock().await;

                    // Re-check (1) & (2): not whiteout / ancestor not occluded by file during copy!
                    if this.whiteout == WhiteoutMode::Memory
                        && this
                            .state
                            .is_whiteout_or_ancestor_whiteout(|s| this.norm_key(s), path.as_ref())
                    {
                        let _ = upper.delete(&ctx, stage_file.as_ref(), DeleteKind::FileOnly).await;
                        return Err(VfsError::not_found("target deleted during copy-up"));
                    }
                    if OverlayNode::ancestor_is_blob(upper.as_ref(), &ctx, path.as_ref()).await {
                        let _ = upper.delete(&ctx, stage_file.as_ref(), DeleteKind::FileOnly).await;
                        return Err(VfsError::new(
                            VfsErrorKind::NotADirectory,
                            "ancestor became file during copy-up",
                        ));
                    }

                    // Re-check (3): did another racing thread already Copy-Up this file?
                    if upper.lookup(&ctx, path.as_ref()).await.is_ok() {
                        let _ = upper.delete(&ctx, stage_file.as_ref(), DeleteKind::FileOnly).await;
                        let (m, h) = upper
                            .open_mutable(
                                &ctx,
                                path.as_ref(),
                                CreateDisposition::OpenExisting,
                                read_access,
                            )
                            .await?;
                        return Ok((this.decorate_meta(path.as_ref(), m, true), h));
                    }

                    // Atomic commit: ensure_parents -> rename(stage, target) -> update state
                    ensure_upper_parents(upper.as_ref(), &ctx, path.as_ref()).await?;
                    upper
                        .rename(&ctx, stage_file.as_ref(), path.as_ref(), false)
                        .await?;
                    this.state.record_copy_up_commit(norm, Some(origin_key));
                    let (m, h) = upper
                        .open_mutable(
                            &ctx,
                            path.as_ref(),
                            CreateDisposition::OpenExisting,
                            read_access,
                        )
                        .await?;
                    Ok((this.decorate_meta(path.as_ref(), m, true), h))
                }
            }
        })
    }

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        let Some(upper) = self.upper.clone() else {
            return MaybeAsync::ready(Err(VfsError::read_only("overlay has no upper layer")));
        };
        if Self::is_hidden_stage_path(path) {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::PermissionDenied,
                "reserved staging path",
            )));
        }
        let this = self.clone();
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        MaybeAsync::pending(async move {
            let _guard = this.state.commit_lock.lock().await;
            if lookup_overlay_async(this.clone(), ctx.clone(), path.clone())
                .await
                .is_ok()
            {
                return Err(VfsError::new(
                    VfsErrorKind::AlreadyExists,
                    format!("already exists: {path}"),
                ));
            }
            let norm = this.norm_key(path.as_ref().as_str());
            let was_whiteout = this.whiteout == WhiteoutMode::Memory
                && this
                    .state
                    .is_whiteout_or_ancestor_whiteout(|s| this.norm_key(s), path.as_ref());
            verify_parent_dir_exists(&this, &ctx, path.as_ref()).await?;
            ensure_upper_parents(upper.as_ref(), &ctx, path.as_ref()).await?;
            let m = upper.create_dir(&ctx, path.as_ref()).await?;
            // Recreating a previously whiteout directory makes it opaque so old lower files don't resurrect!
            this.state.clear_whiteout_and_set_opaque(norm, was_whiteout);
            Ok(this.decorate_meta(path.as_ref(), m, true))
        })
    }

    fn check_deletable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        let Some(upper) = self.upper.clone() else {
            return MaybeAsync::ready(Err(VfsError::read_only("overlay has no upper layer")));
        };
        let this = self.clone();
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        MaybeAsync::pending(async move {
            let meta = lookup_overlay_async(this.clone(), ctx.clone(), path.clone()).await?;
            match (meta.is_dir(), kind) {
                (false, DeleteKind::DirOnly) => {
                    return Err(VfsError::new(VfsErrorKind::NotADirectory, "not a dir"));
                }
                (true, DeleteKind::FileOnly) => {
                    return Err(VfsError::new(VfsErrorKind::IsADirectory, "is a dir"));
                }
                (true, _) => {
                    let entries =
                        list_overlay_async(this.clone(), ctx.clone(), path.clone(), Some(1))
                            .await?;
                    if !entries.is_empty() {
                        return Err(VfsError::new(
                            VfsErrorKind::DirectoryNotEmpty,
                            "directory not empty",
                        ));
                    }
                }
                (false, _) => {}
            }
            if this.whiteout == WhiteoutMode::None && upper.lookup(&ctx, path.as_ref()).await.is_err() {
                return Err(VfsError::read_only(
                    "cannot delete lower-only entry with whiteout = none",
                ));
            }
            Ok(())
        })
    }

    fn delete(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        let Some(upper) = self.upper.clone() else {
            return MaybeAsync::ready(Err(VfsError::read_only("overlay has no upper layer")));
        };
        if Self::is_hidden_stage_path(path) {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::PermissionDenied,
                "reserved staging path",
            )));
        }
        let this = self.clone();
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        MaybeAsync::pending(async move {
            let _guard = this.state.commit_lock.lock().await;

            let meta = lookup_overlay_async(this.clone(), ctx.clone(), path.clone()).await?;
            if meta.is_dir() {
                if kind == DeleteKind::FileOnly {
                    return Err(VfsError::new(VfsErrorKind::IsADirectory, "is a dir"));
                }
                let entries =
                    list_overlay_async(this.clone(), ctx.clone(), path.clone(), Some(1)).await?;
                if !entries.is_empty() {
                    return Err(VfsError::new(
                        VfsErrorKind::DirectoryNotEmpty,
                        "directory not empty",
                    ));
                }
            } else if kind == DeleteKind::DirOnly {
                return Err(VfsError::new(VfsErrorKind::NotADirectory, "not a dir"));
            }

            let in_upper = upper.lookup(&ctx, path.as_ref()).await.is_ok();
            let mut in_lower = false;
            for layer in this.layers.iter() {
                if layer.lookup(&ctx, path.as_ref()).await.is_ok() {
                    in_lower = true;
                    break;
                }
            }

            if !in_upper && this.whiteout == WhiteoutMode::None {
                return Err(VfsError::read_only(
                    "cannot delete lower-only entry with whiteout = none",
                ));
            }
            if in_upper {
                upper.delete(&ctx, path.as_ref(), kind).await?;
            }
            if in_lower && this.whiteout == WhiteoutMode::Memory {
                this.state.record_whiteout(this.norm_key(path.as_ref().as_str()));
            }
            Ok(())
        })
    }

    fn rename(
        &self,
        ctx: &IoCtx,
        from: VfsPathRef<'_>,
        to: VfsPathRef<'_>,
        replace_if_exists: bool,
    ) -> MaybeAsync<VfsResult<()>> {
        let Some(upper) = self.upper.clone() else {
            return MaybeAsync::ready(Err(VfsError::read_only("overlay has no upper layer")));
        };
        if Self::is_hidden_stage_path(from) || Self::is_hidden_stage_path(to) {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::PermissionDenied,
                "reserved staging path",
            )));
        }
        let this = self.clone();
        let ctx = ctx.clone();
        let from = from.to_owned_path();
        let to = to.to_owned_path();
        MaybeAsync::pending(async move {
            let src_meta = lookup_overlay_async(this.clone(), ctx.clone(), from.clone()).await?;
            let in_lower = {
                let mut hit = false;
                for layer in this.layers.iter() {
                    if layer.lookup(&ctx, from.as_ref()).await.is_ok() {
                        hit = true;
                        break;
                    }
                }
                hit
            };

            // Lower directory rename ALWAYS returns CrossDevice (no LogicalRedirect!).
            if src_meta.is_dir() && in_lower {
                return Err(VfsError::new(
                    VfsErrorKind::CrossDevice,
                    "cannot rename directory backed by lower layer",
                ));
            }

            // If lower-only file and whiteout == None, cannot hide `from` -> CrossDevice!
            if in_lower && this.whiteout == WhiteoutMode::None {
                return Err(VfsError::new(
                    VfsErrorKind::CrossDevice,
                    "cannot rename lower file with whiteout = none",
                ));
            }

            // If lower-only file (not yet in upper), Copy-Up `from` into `upper` first.
            if upper.lookup(&ctx, from.as_ref()).await.is_err() {
                let (_, _h) = this
                    .open_mutable(&ctx, from.as_ref(), CreateDisposition::OpenExisting, false)
                    .await?;
            }

            let _guard = this.state.commit_lock.lock().await;
            if !replace_if_exists
                && lookup_overlay_async(this.clone(), ctx.clone(), to.clone())
                    .await
                    .is_ok()
            {
                return Err(VfsError::new(
                    VfsErrorKind::AlreadyExists,
                    format!("rename target exists: {to}"),
                ));
            }
            verify_parent_dir_exists(&this, &ctx, to.as_ref()).await?;
            ensure_upper_parents(upper.as_ref(), &ctx, to.as_ref()).await?;
            upper
                .rename(&ctx, from.as_ref(), to.as_ref(), replace_if_exists)
                .await?;
            let from_norm = this.norm_key(from.as_ref().as_str());
            let to_norm = this.norm_key(to.as_ref().as_str());
            let prev_origin = this.state.origin_key(&from_norm).or(Some(src_meta.key));
            if in_lower && this.whiteout == WhiteoutMode::Memory {
                this.state.record_whiteout(from_norm);
            }
            this.state.record_copy_up_commit(to_norm, prev_origin);
            Ok(())
        })
    }

    fn set_basic_attrs(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        patch: BasicAttrPatch,
    ) -> MaybeAsync<VfsResult<()>> {
        let Some(upper) = self.upper.clone() else {
            return MaybeAsync::ready(Err(VfsError::read_only("overlay has no upper layer")));
        };
        let this = self.clone();
        let ctx = ctx.clone();
        let path = path.to_owned_path();
        MaybeAsync::pending(async move {
            let meta = lookup_overlay_async(this.clone(), ctx.clone(), path.clone()).await?;
            if upper.lookup(&ctx, path.as_ref()).await.is_err() {
                if meta.is_blob() {
                    let (_, h) = this
                        .open_mutable(&ctx, path.as_ref(), CreateDisposition::OpenExisting, false)
                        .await?;
                    return h.set_basic_attrs(&ctx, patch).await;
                }
                ensure_upper_parents(upper.as_ref(), &ctx, path.as_ref()).await?;
                let _ = upper.create_dir(&ctx, path.as_ref()).await;
            }
            upper.set_basic_attrs(&ctx, path.as_ref(), patch).await
        })
    }
}
