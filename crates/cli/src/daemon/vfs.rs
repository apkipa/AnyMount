use std::sync::Arc;

use anymount_core::{
    BlobExecutor, BlobPlan, CreateDisposition, DeleteKind, FsNode, IoCtx, Mutability,
    MutableBlobHandle, NodeMeta, SinkExecModel, VfsPath, WriteOffset,
};
use anymount_graph::LogicalGraph;

use crate::daemon::DaemonState;
use crate::daemon::api::{LsEntryDto, LsResponseDto, VfsCopyRequest, VfsCopyResponse};

const MAX_READ_SLICE: usize = 4 * 1024 * 1024;
const COPY_CHUNK_BYTES: usize = 256 * 1024;

impl DaemonState {
    /// Resolves and caches an `AsyncEventLoop`-bound `Arc<dyn FsNode>` strictly by VFS `Node` ID,
    /// sharing `slot.registry` with any running mounts of the same graph.
    async fn resolve_vfs_node(
        &self,
        graph_name: &str,
        node: Option<&str>,
    ) -> Result<(String, Arc<dyn FsNode>, Option<String>), String> {
        let mut map = self.graphs.lock().await;
        let slot = map
            .get_mut(graph_name)
            .ok_or_else(|| format!("graph '{graph_name}' not found"))?;

        let factories = self.factories();
        let parsed = LogicalGraph::from_toml_str(&slot.raw_toml, &factories)
            .map_err(|e| e.to_string())?;

        let node_id = if let Some(nid) = node.filter(|s| !s.is_empty()) {
            nid.to_string()
        } else if let Some(first_sink) = parsed.config().sinks.values().next() {
            first_sink.root.clone()
        } else if let Some(term) = slot.node_summaries.first() {
            term.id.clone()
        } else {
            parsed
                .config()
                .nodes
                .keys()
                .next()
                .cloned()
                .ok_or_else(|| format!("graph '{graph_name}' contains no VFS nodes"))?
        };

        let exclusive_owner = slot.exclusive_nodes.get(&node_id).cloned();

        if let Some(cached) = slot.browse_cache.get(&node_id) {
            return Ok((node_id, Arc::clone(cached), exclusive_owner));
        }

        let compiled = parsed
            .compile_node(
                &node_id,
                SinkExecModel::AsyncEventLoop,
                &factories,
                &slot.registry,
            )
            .map_err(|e| e.to_string())?;
        slot.browse_cache
            .insert(node_id.clone(), Arc::clone(&compiled));
        Ok((node_id, compiled, exclusive_owner))
    }

    async fn resolve_writable_vfs_node(
        &self,
        graph_name: &str,
        node: &str,
    ) -> Result<Arc<dyn FsNode>, String> {
        let (nid, root, exclusive_owner) = self.resolve_vfs_node(graph_name, Some(node)).await?;
        if let Some(owner) = exclusive_owner {
            return Err(format!(
                "node '{nid}' is exclusively owned by '{owner}' and cannot be modified directly"
            ));
        }
        if root.capabilities().mutability == Mutability::ReadOnly {
            return Err(format!("node '{nid}' is read-only"));
        }
        Ok(root)
    }

    pub async fn list_dir(
        &self,
        name: &str,
        node: Option<&str>,
        path: &str,
    ) -> Result<LsResponseDto, String> {
        let (node_id, root, exclusive_owner) = self.resolve_vfs_node(name, node).await?;
        let writable =
            root.capabilities().mutability != Mutability::ReadOnly && exclusive_owner.is_none();
        let vfs_path = VfsPath::parse_posix(path).map_err(|e| e.to_string())?;
        let ctx = IoCtx::default();
        let mut items = root
            .list(&ctx, vfs_path.as_ref(), None)
            .await
            .map_err(|e| e.to_string())?;
        items.sort_by(|a, b| {
            b.is_dir()
                .cmp(&a.is_dir())
                .then_with(|| a.canonical_name.to_lowercase().cmp(&b.canonical_name.to_lowercase()))
        });
        let entries = items
            .into_iter()
            .map(|m| {
                let modified_ms = m
                    .timestamps
                    .modified
                    .map(|ts| ts.secs() * 1000 + i64::from(ts.nanos() / 1_000_000));
                LsEntryDto {
                    name: m.canonical_name.to_string(),
                    is_dir: m.is_dir(),
                    size: m.blob_size(),
                    modified_ms,
                    readonly: m.readonly_attr,
                }
            })
            .collect();
        let norm_path = if vfs_path.as_ref().is_root() {
            "/".to_string()
        } else {
            format!("/{}", vfs_path.as_ref().as_str())
        };
        Ok(LsResponseDto {
            graph: name.to_string(),
            node: node_id,
            path: norm_path,
            writable,
            exclusive_owner,
            entries,
        })
    }

    /// Opens a file's [`BlobPlan`] for full chunked streaming download (never truncated).
    pub async fn open_read_plan(
        &self,
        name: &str,
        node: Option<&str>,
        path: &str,
    ) -> Result<(NodeMeta, BlobPlan), String> {
        let (_, root, _) = self.resolve_vfs_node(name, node).await?;
        let vfs_path = VfsPath::parse_posix(path).map_err(|e| e.to_string())?;
        let ctx = IoCtx::default();
        root.open_read(&ctx, vfs_path.as_ref())
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn read_file_slice(
        &self,
        name: &str,
        node: Option<&str>,
        path: &str,
        offset: u64,
        len: usize,
    ) -> Result<(anymount_core::Bytes, Option<u64>), String> {
        let (meta, plan) = self.open_read_plan(name, node, path).await?;
        let ctx = IoCtx::default();
        let bytes = BlobExecutor::read_owned(&plan, &ctx, offset, len.min(MAX_READ_SLICE))
            .await
            .map_err(|e| e.to_string())?;
        Ok((bytes, meta.blob_size()))
    }

    pub async fn vfs_mkdir(&self, name: &str, node: &str, path: &str) -> Result<(), String> {
        let root = self.resolve_writable_vfs_node(name, node).await?;
        let vfs_path = VfsPath::parse_posix(path).map_err(|e| e.to_string())?;
        if vfs_path.as_ref().is_root() {
            return Err("cannot create root directory".to_string());
        }
        let ctx = IoCtx::default();
        root.create_dir(&ctx, vfs_path.as_ref())
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn vfs_rename(
        &self,
        name: &str,
        node: &str,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<(), String> {
        let root = self.resolve_writable_vfs_node(name, node).await?;
        let from_p = VfsPath::parse_posix(from).map_err(|e| e.to_string())?;
        let to_p = VfsPath::parse_posix(to).map_err(|e| e.to_string())?;
        let ctx = IoCtx::default();
        root.rename(&ctx, from_p.as_ref(), to_p.as_ref(), replace)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn vfs_delete(
        &self,
        name: &str,
        node: &str,
        path: &str,
        recursive: bool,
    ) -> Result<(), String> {
        let root = self.resolve_writable_vfs_node(name, node).await?;
        let vfs_path = VfsPath::parse_posix(path).map_err(|e| e.to_string())?;
        if vfs_path.as_ref().is_root() {
            return Err("cannot delete root directory".to_string());
        }
        let ctx = IoCtx::default();
        let meta = root
            .lookup(&ctx, vfs_path.as_ref())
            .await
            .map_err(|e| e.to_string())?;
        if meta.is_dir() && recursive {
            delete_dir_recursive(&root, &ctx, vfs_path).await
        } else {
            root.delete(&ctx, vfs_path.as_ref(), DeleteKind::Any)
                .await
                .map_err(|e| e.to_string())
        }
    }

    pub async fn vfs_open_upload(
        &self,
        name: &str,
        node: &str,
        path: &str,
    ) -> Result<Box<dyn MutableBlobHandle>, String> {
        let root = self.resolve_writable_vfs_node(name, node).await?;
        let vfs_path = VfsPath::parse_posix(path).map_err(|e| e.to_string())?;
        if vfs_path.as_ref().is_root() {
            return Err("upload path must be a file path".to_string());
        }
        let ctx = IoCtx::default();
        let (_, handle) = root
            .open_mutable(&ctx, vfs_path.as_ref(), CreateDisposition::CreateOrTruncate, false)
            .await
            .map_err(|e| e.to_string())?;
        Ok(handle)
    }

    /// Streams files & directories from `(src_graph, src_node)` into `(dst_graph, dst_node)`
    /// entirely inside the daemon with zero browser memory buffering.
    pub async fn vfs_copy(&self, req: VfsCopyRequest) -> Result<VfsCopyResponse, String> {
        if req.src_paths.is_empty() {
            return Err("no source paths specified".to_string());
        }
        let (src_nid, src_fs, _) = self
            .resolve_vfs_node(&req.src_graph, Some(&req.src_node))
            .await?;
        let dst_fs = self
            .resolve_writable_vfs_node(&req.dst_graph, &req.dst_node)
            .await?;

        let dst_dir = VfsPath::parse_posix(&req.dst_dir).map_err(|e| e.to_string())?;
        let same_vfs = req.src_graph == req.dst_graph && src_nid == req.dst_node;
        let ctx = IoCtx::default();

        let mut stats = VfsCopyResponse {
            files_copied: 0,
            dirs_created: 0,
            bytes_copied: 0,
        };

        for raw_src in &req.src_paths {
            let src_path = VfsPath::parse_posix(raw_src).map_err(|e| e.to_string())?;
            if src_path.as_ref().is_root() {
                return Err("cannot copy VFS root directly".to_string());
            }
            let base_name = src_path
                .as_ref()
                .as_str()
                .rsplit('/')
                .next()
                .ok_or_else(|| format!("invalid source path '{raw_src}'"))?;
            let target_path = join_vfs_path(&dst_dir, base_name)?;

            if same_vfs && is_same_or_descendant(&src_path, &target_path) {
                return Err(format!(
                    "cannot copy '/{}' into itself ('/{}')",
                    src_path.as_ref().as_str(),
                    target_path.as_ref().as_str()
                ));
            }

            copy_entry_recursive(
                &src_fs,
                &dst_fs,
                &ctx,
                src_path,
                target_path,
                req.overwrite,
                &mut stats,
            )
            .await?;
        }

        Ok(stats)
    }
}

fn join_vfs_path(dir: &VfsPath, name: &str) -> Result<VfsPath, String> {
    let raw = if dir.as_ref().is_root() {
        format!("/{name}")
    } else {
        format!("/{}/{name}", dir.as_ref().as_str())
    };
    VfsPath::parse_posix(&raw).map_err(|e| e.to_string())
}

fn is_same_or_descendant(src: &VfsPath, dst: &VfsPath) -> bool {
    let s = src.as_ref().as_str();
    let d = dst.as_ref().as_str();
    d == s || (d.starts_with(s) && d.as_bytes().get(s.len()) == Some(&b'/'))
}

async fn delete_dir_recursive(
    root: &Arc<dyn FsNode>,
    ctx: &IoCtx,
    dir_path: VfsPath,
) -> Result<(), String> {
    let mut stack: Vec<(VfsPath, bool)> = vec![(dir_path, false)];
    while let Some((cur, visited)) = stack.pop() {
        if visited {
            root.delete(ctx, cur.as_ref(), DeleteKind::DirOnly)
                .await
                .map_err(|e| e.to_string())?;
            continue;
        }
        let entries = root
            .list(ctx, cur.as_ref(), None)
            .await
            .map_err(|e| e.to_string())?;
        stack.push((cur.clone(), true));
        for entry in entries {
            let child = join_vfs_path(&cur, &entry.canonical_name)?;
            if entry.is_dir() {
                stack.push((child, false));
            } else {
                root.delete(ctx, child.as_ref(), DeleteKind::FileOnly)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

async fn copy_entry_recursive(
    src_fs: &Arc<dyn FsNode>,
    dst_fs: &Arc<dyn FsNode>,
    ctx: &IoCtx,
    src_root: VfsPath,
    dst_root: VfsPath,
    overwrite: bool,
    stats: &mut VfsCopyResponse,
) -> Result<(), String> {
    let mut queue: Vec<(VfsPath, VfsPath)> = vec![(src_root, dst_root)];
    while let Some((sp, dp)) = queue.pop() {
        let meta = src_fs
            .lookup(ctx, sp.as_ref())
            .await
            .map_err(|e| e.to_string())?;
        if meta.is_dir() {
            match dst_fs.create_dir(ctx, dp.as_ref()).await {
                Ok(_) => stats.dirs_created += 1,
                Err(e) if overwrite && e.kind() == anymount_core::VfsErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.to_string()),
            }
            let children = src_fs
                .list(ctx, sp.as_ref(), None)
                .await
                .map_err(|e| e.to_string())?;
            for ch in children {
                let cs = join_vfs_path(&sp, &ch.canonical_name)?;
                let cd = join_vfs_path(&dp, &ch.canonical_name)?;
                queue.push((cs, cd));
            }
        } else {
            let (_, plan) = src_fs
                .open_read(ctx, sp.as_ref())
                .await
                .map_err(|e| e.to_string())?;
            let disp = if overwrite {
                CreateDisposition::CreateOrTruncate
            } else {
                CreateDisposition::CreateNew
            };
            let (_, handle) = dst_fs
                .open_mutable(ctx, dp.as_ref(), disp, false)
                .await
                .map_err(|e| e.to_string())?;

            let mut offset = 0u64;
            loop {
                let chunk = BlobExecutor::read_owned(&plan, ctx, offset, COPY_CHUNK_BYTES)
                    .await
                    .map_err(|e| e.to_string())?;
                if chunk.is_empty() {
                    break;
                }
                let n = chunk.len() as u64;
                handle
                    .write_owned(ctx, WriteOffset::At(offset), chunk)
                    .await
                    .map_err(|e| e.to_string())?;
                offset += n;
                stats.bytes_copied += n;
            }
            handle.flush(ctx).await.map_err(|e| e.to_string())?;
            stats.files_copied += 1;
        }
    }
    Ok(())
}
