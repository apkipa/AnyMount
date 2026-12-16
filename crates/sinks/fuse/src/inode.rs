//! Non-blocking `Inode <-> VfsPath` table keyed by `NodeKey` with `ROOT_INO = 1` pinned.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use anymount_core::{MutableBlobHandle, NodeKey, NodeMeta, VfsPath};
use fuse3::Inode;
use parking_lot::RwLock;

pub(crate) const ROOT_INO: Inode = 1;

struct InodeEntry {
    /// Current canonical VFS path, or `None` once unlinked while still referenced (`nlookup > 0`).
    path: Option<VfsPath>,
    /// Parent inode used for `".."` entries (`ROOT_INO` for root).
    parent: Inode,
    /// Kernel lookup reference count (`+1` on `lookup`/`mkdir`/`create`/`readdirplus`, `-n` on `forget`).
    nlookup: u64,
    /// Whether this inode represents a directory (used to detect type flips and rewrite
    /// cached descendants on `rename`).
    is_dir: bool,
    /// Canonical non-root `NodeKey` observed when this inode was allocated.
    origin_key: NodeKey,
    /// Lazily recorded metadata (populated on `open`/`opendir`/`create`/`setattr`), serving
    /// `getattr(inode, fh = None)` after `unlink-while-open`.
    last_meta: Option<NodeMeta>,
    /// Non-owning links to open mutable handles on this inode so `fstat(fd)` / `setattr` on an
    /// unlinked-and-written file still reports live size/timestamps even with multiple writers.
    active_mutables: Vec<Weak<dyn MutableBlobHandle>>,
}

pub(crate) enum InodeAttrTarget {
    Linked(VfsPath),
    UnlinkedMutable(Arc<dyn MutableBlobHandle>),
    UnlinkedCached(NodeMeta),
}

struct InodeTableInner {
    by_ino: HashMap<Inode, InodeEntry>,
    by_path: HashMap<VfsPath, Inode>,
}

/// Lightweight `Inode <-> VfsPath` table keyed primarily by `NodeKey` and protected by a
/// synchronous `parking_lot::RwLock`.
///
/// Critical invariants:
/// - The lock is NEVER held across `.await` points.
/// - Hot file I/O (`read`/`write`/`flush`/`fsync`/`release`/`releasedir`) never touches `InodeTable`.
/// - Non-root inodes default to `NodeKey::from_non_root(meta.key.as_u64())` so plain `readdir`
///   `d_ino` matches `lookup`/`stat` `st_ino`; top-level root is pinned to `ROOT_INO = 1`.
/// - Each `InodeEntry` stores its own full `VfsPath`, so `forget` on a parent directory never
///   invalidates any still-referenced child inode.
pub(crate) struct InodeTable {
    inner: RwLock<InodeTableInner>,
}

impl InodeTable {
    pub(crate) fn new() -> Self {
        let mut by_ino = HashMap::new();
        let mut by_path = HashMap::new();
        by_ino.insert(
            ROOT_INO,
            InodeEntry {
                path: Some(VfsPath::root()),
                parent: ROOT_INO,
                nlookup: 1,
                is_dir: true,
                origin_key: NodeKey::ROOT,
                last_meta: None,
                active_mutables: Vec::new(),
            },
        );
        by_path.insert(VfsPath::root(), ROOT_INO);
        Self {
            inner: RwLock::new(InodeTableInner { by_ino, by_path }),
        }
    }

    #[inline]
    pub(crate) fn resolve_path(&self, ino: Inode) -> Option<VfsPath> {
        self.inner
            .read()
            .by_ino
            .get(&ino)
            .and_then(|e| e.path.clone())
    }

    #[inline]
    pub(crate) fn parent_ino(&self, ino: Inode) -> Inode {
        self.inner
            .read()
            .by_ino
            .get(&ino)
            .map(|e| e.parent)
            .unwrap_or(ROOT_INO)
    }

    #[inline]
    pub(crate) fn existing_ino(&self, path: &VfsPath) -> Option<Inode> {
        self.inner.read().by_path.get(path).copied()
    }

    #[inline]
    pub(crate) fn resolve_attr_target(&self, ino: Inode) -> Option<InodeAttrTarget> {
        let inner = self.inner.read();
        let entry = inner.by_ino.get(&ino)?;
        if let Some(ref p) = entry.path {
            return Some(InodeAttrTarget::Linked(p.clone()));
        }
        if let Some(handle) = entry.active_mutables.iter().rev().find_map(Weak::upgrade) {
            return Some(InodeAttrTarget::UnlinkedMutable(handle));
        }
        entry.last_meta.clone().map(InodeAttrTarget::UnlinkedCached)
    }

    #[inline]
    pub(crate) fn record_meta(&self, ino: Inode, meta: &NodeMeta) {
        if let Some(entry) = self.inner.write().by_ino.get_mut(&ino) {
            entry.last_meta = Some(meta.clone());
        }
    }

    #[inline]
    pub(crate) fn record_mutable_handle(&self, ino: Inode, handle: &Arc<dyn MutableBlobHandle>) {
        if let Some(entry) = self.inner.write().by_ino.get_mut(&ino) {
            entry.active_mutables.retain(|w| w.strong_count() > 0);
            entry.active_mutables.push(Arc::downgrade(handle));
        }
    }

    /// Returns the FUSE inode for `path` (derived from `meta.key`), creating a new entry if
    /// absent and incrementing `nlookup` by 1. On file<->dir flip or external replacement,
    /// detaches the old inode from `by_path` (keeping it in `by_ino` until `FORGET`) and allocates
    /// a fresh inode.
    pub(crate) fn lookup_or_insert(&self, parent: Inode, path: VfsPath, meta: &NodeMeta) -> Inode {
        if path.is_root() {
            return ROOT_INO;
        }
        let is_dir = meta.is_dir();
        let preferred = NodeKey::from_non_root(meta.key.as_u64());

        let mut inner = self.inner.write();
        if let Some(&old_ino) = inner.by_path.get(&path)
            && let Some(old_entry) = inner.by_ino.get_mut(&old_ino)
        {
            if old_ino != ROOT_INO && old_entry.is_dir == is_dir && old_entry.origin_key == preferred
            {
                old_entry.parent = parent;
                old_entry.nlookup = old_entry.nlookup.saturating_add(1);
                return old_ino;
            }
            if old_ino != ROOT_INO {
                old_entry.path = None;
            }
            inner.by_path.remove(&path);
        }

        let mut candidate = preferred;
        let mut salt = 1u64;
        while inner.by_ino.contains_key(&candidate.as_u64()) {
            candidate = preferred.derive(salt);
            salt = salt.wrapping_add(1);
        }
        let ino = candidate.as_u64();
        inner.by_path.insert(path.clone(), ino);
        inner.by_ino.insert(
            ino,
            InodeEntry {
                path: Some(path),
                parent,
                nlookup: 1,
                is_dir,
                origin_key: preferred,
                last_meta: None,
                active_mutables: Vec::new(),
            },
        );
        ino
    }

    pub(crate) fn unlink_path(&self, path: &VfsPath) {
        let mut inner = self.inner.write();
        Self::unlink_path_locked(&mut inner, path);
    }

    fn unlink_path_locked(inner: &mut InodeTableInner, path: &VfsPath) {
        if path.is_root() {
            return;
        }
        if let Some(ino) = inner.by_path.remove(path)
            && ino != ROOT_INO
            && let Some(entry) = inner.by_ino.get_mut(&ino)
        {
            entry.path = None;
        }
    }

    pub(crate) fn rename_path(&self, from: &VfsPath, to: &VfsPath, new_parent: Inode) {
        if from == to {
            return;
        }
        let mut inner = self.inner.write();
        Self::unlink_path_locked(&mut inner, to);

        let Some(moved_ino) = inner.by_path.remove(from) else {
            return;
        };
        let is_dir = if let Some(entry) = inner.by_ino.get_mut(&moved_ino) {
            entry.path = Some(to.clone());
            entry.parent = new_parent;
            entry.is_dir
        } else {
            false
        };
        inner.by_path.insert(to.clone(), moved_ino);

        if is_dir {
            let descendants: Vec<(VfsPath, VfsPath, Inode)> = inner
                .by_path
                .iter()
                .filter_map(|(p, &child_ino)| {
                    let rel = p.as_ref().strip_prefix(from.as_ref())?;
                    (!rel.is_root()).then(|| (p.clone(), to.as_ref().join(rel), child_ino))
                })
                .collect();

            for (old_p, new_p, child_ino) in descendants {
                inner.by_path.remove(&old_p);
                if let Some(entry) = inner.by_ino.get_mut(&child_ino) {
                    entry.path = Some(new_p.clone());
                }
                inner.by_path.insert(new_p, child_ino);
            }
        }
    }

    pub(crate) fn forget(&self, ino: Inode, nlookup: u64) {
        if ino == ROOT_INO || nlookup == 0 {
            return;
        }
        let mut inner = self.inner.write();
        Self::forget_locked(&mut inner, ino, nlookup);
    }

    pub(crate) fn batch_forget(&self, inodes: &[(Inode, u64)]) {
        let mut inner = self.inner.write();
        for &(ino, nlookup) in inodes {
            if ino != ROOT_INO && nlookup > 0 {
                Self::forget_locked(&mut inner, ino, nlookup);
            }
        }
    }

    fn forget_locked(inner: &mut InodeTableInner, ino: Inode, nlookup: u64) {
        let evict = match inner.by_ino.get_mut(&ino) {
            Some(entry) => {
                entry.nlookup = entry.nlookup.saturating_sub(nlookup);
                entry.nlookup == 0
            }
            None => false,
        };
        if evict
            && let Some(entry) = inner.by_ino.remove(&ino)
            && let Some(path) = entry.path
            && inner.by_path.get(&path) == Some(&ino)
        {
            inner.by_path.remove(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anymount_core::{BlobMeta, NodeKind, Timestamps};

    fn dummy_dir_meta(name: &str, key: u64) -> NodeMeta {
        NodeMeta {
            key: NodeKey::from_non_root(key),
            canonical_name: Arc::from(name),
            kind: NodeKind::Tree,
            timestamps: Timestamps::default(),
            readonly_attr: false,
            attrs: None,
        }
    }

    fn dummy_file_meta(name: &str, key: u64, size: u64) -> NodeMeta {
        NodeMeta {
            key: NodeKey::from_non_root(key),
            canonical_name: Arc::from(name),
            kind: NodeKind::Blob(BlobMeta {
                size: Some(size),
                transform_hash: 0,
            }),
            timestamps: Timestamps::default(),
            readonly_attr: false,
            attrs: None,
        }
    }

    #[test]
    fn inode_table_uses_node_key_handles_type_flips_and_preserves_children_on_parent_forget() {
        let tbl = InodeTable::new();
        let ma = dummy_dir_meta("a", 0x100);
        let msub = dummy_dir_meta("sub", 0x200);
        let mf = dummy_file_meta("f.txt", 0x300, 12);

        // Root always pins to `ROOT_INO = 1` even if an operator derived its `NodeKey`.
        assert_eq!(
            tbl.lookup_or_insert(ROOT_INO, VfsPath::root(), &dummy_dir_meta("", 0x9999)),
            ROOT_INO
        );

        let dir_a = tbl.lookup_or_insert(ROOT_INO, VfsPath::parse_posix("/a").unwrap(), &ma);
        assert_eq!(dir_a, 0x100);
        let dir_sub = tbl.lookup_or_insert(dir_a, VfsPath::parse_posix("/a/sub").unwrap(), &msub);
        assert_eq!(dir_sub, 0x200);
        let file_f =
            tbl.lookup_or_insert(dir_sub, VfsPath::parse_posix("/a/sub/f.txt").unwrap(), &mf);
        assert_eq!(file_f, 0x300);

        // Bare `lookup_or_insert` does NOT retain `NodeMeta` until explicitly opened/recorded.
        assert!(tbl.inner.read().by_ino.get(&file_f).unwrap().last_meta.is_none());

        // Forgetting an intermediate directory must NOT break resolving a live child.
        tbl.forget(dir_sub, 1);
        assert_eq!(tbl.resolve_path(dir_sub), None);
        assert_eq!(
            tbl.resolve_path(file_f).unwrap().as_ref().as_str(),
            "a/sub/f.txt"
        );

        // Renaming `/a` -> `/b` updates `/a` and every cached descendant under `/a`.
        tbl.rename_path(
            &VfsPath::parse_posix("/a").unwrap(),
            &VfsPath::parse_posix("/b").unwrap(),
            ROOT_INO,
        );
        assert_eq!(tbl.resolve_path(dir_a).unwrap().as_ref().as_str(), "b");
        assert_eq!(
            tbl.resolve_path(file_f).unwrap().as_ref().as_str(),
            "b/sub/f.txt"
        );

        // External file->dir type flip at the same path even with the SAME `NodeKey` must
        // detach old inode and allocate a distinct new inode (reused on subsequent lookups).
        let p_f = VfsPath::parse_posix("/b/sub/f.txt").unwrap();
        let dir_f_same_key = dummy_dir_meta("f.txt", 0x300);
        let ino_flipped = tbl.lookup_or_insert(dir_a, p_f.clone(), &dir_f_same_key);
        assert_ne!(ino_flipped, file_f);
        assert_eq!(tbl.resolve_path(file_f), None);
        assert_eq!(
            tbl.lookup_or_insert(dir_a, p_f.clone(), &dir_f_same_key),
            ino_flipped
        );
        tbl.forget(file_f, 1);
        assert_eq!(tbl.existing_ino(&p_f), Some(ino_flipped));

        // External replacement with a new `NodeKey` switches inode cleanly to the new `NodeKey`.
        let mf_new = dummy_file_meta("f.txt", 0x400, 99);
        let ino_replaced = tbl.lookup_or_insert(dir_a, p_f.clone(), &mf_new);
        assert_eq!(ino_replaced, 0x400);
        assert_eq!(tbl.resolve_path(ino_flipped), None);
        tbl.forget(ino_flipped, 2);
        assert_eq!(tbl.existing_ino(&p_f), Some(ino_replaced));

        // Unlink on root is a strict no-op.
        tbl.unlink_path(&VfsPath::root());
        assert_eq!(tbl.existing_ino(&VfsPath::root()), Some(ROOT_INO));
    }
}
