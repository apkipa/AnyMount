//! Normalized compact Arena archive tree enforcing Zip Slip rejection, implicit directory
//! synthesis, and [`DuplicateEntryPolicy`] uniformly across all archive formats.
//!
//! Stores all segment names in a single contiguous UTF-8 buffer (never repeating common ancestor
//! prefixes across entries), packs directories/files/sorted children into flat `Vec`s, and uses
//! `hashbrown::HashTable` + `rustc_hash::FxHasher` during construction for zero-allocation path
//! deduplication.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use anymount_core::{NodeAttrs, Timestamps, VfsError, VfsPath, VfsPathRef, VfsResult};
use hashbrown::HashTable;
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHasher};

/// Directories with more children than this lazily build a per-directory lowercase lookup table
/// when hit by a case-insensitive fallback (avoiding both O(N) scans in huge flat folders and
/// whole-archive case-fold index allocations on multi-million-entry archives).
const LARGE_DIR_CI_THRESHOLD: usize = 64;
const ROOT_DIR_ID: u32 = 0;
const NO_PARENT_DIR: u32 = u32::MAX;
const CHILD_IS_DIR_BIT: u32 = 1 << 31;
const CHILD_INDEX_MASK: u32 = !CHILD_IS_DIR_BIT;

/// Policy for handling duplicate normalized paths inside an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(rename_all = "snake_case"))]
pub enum DuplicateEntryPolicy {
    #[default]
    LastWins,
    FirstWins,
    Error,
}

impl DuplicateEntryPolicy {
    pub const fn as_u64(self) -> u64 {
        match self {
            Self::LastWins => 1,
            Self::FirstWins => 2,
            Self::Error => 3,
        }
    }
}

/// Strategy used during directory `list()` / path routing to identify candidate archive blobs.
///
/// Once a candidate blob is actually entered, format selection is **always magic-first** with
/// suffix fallback so renamed/multi-format containers (e.g. `.pak` holding ZIP/7z/RAR) resolve
/// accurately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(rename_all = "snake_case"))]
pub enum DetectMode {
    /// Zero extra I/O during `list()`: candidate blobs are matched strictly by suffix list
    /// (preventing remote I/O storms and preventing `.docx`/`.xlsx`/`.jar` from turning into folders).
    #[default]
    Suffix,
    /// Opt-in header magic probing (first 32 bytes) during `list()` / `lookup()` to expose
    /// extensionless archive blobs directly as directories.
    Magic,
}

/// Normalized per-file metadata materialized on demand from [`ArchiveTree`].
#[derive(Debug, Clone)]
pub struct ArchiveEntryMeta {
    /// Format-private entry identifier (typically index into the format's record `Vec`).
    pub entry_id: usize,
    pub path: VfsPath,
    pub size: u64,
    pub timestamps: Timestamps,
    /// Optional internal read-only pipeline attributes (e.g. `cri.subkey`, `video.fps`).
    pub attrs: Option<NodeAttrs>,
    /// Optional archive format ID declared by the outer container's own TOC (e.g. UnityFS
    /// `DirectoryInfo.flags & 0x4` -> `Some("unity_assets")`), allowing nested unpacking in
    /// `DetectMode::Suffix` with zero header probing or payload decompression.
    pub format_hint: Option<&'static str>,
}

/// Byte span of a single UTF-8 segment name inside [`ArchiveTree::names`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NameSpan {
    start: u32,
    len: u32,
}

impl NameSpan {
    const EMPTY: Self = Self { start: 0, len: 0 };

    #[inline]
    fn slice(self, arena: &str) -> &str {
        let s = self.start as usize;
        let e = s + self.len as usize;
        &arena[s..e]
    }
}

#[derive(Debug, Clone)]
struct FileNode {
    parent_dir: u32,
    name: NameSpan,
    entry_id: usize,
    size: u64,
    timestamps: Timestamps,
    attrs: Option<NodeAttrs>,
    format_hint: Option<&'static str>,
}

#[derive(Debug, Clone, Copy)]
struct DirNode {
    parent_dir: u32,
    name: NameSpan,
    children_start: u32,
    children_len: u32,
}

#[derive(Debug, Clone, Copy)]
struct ChildSlot {
    name: NameSpan,
    tagged_idx: u32,
}

impl ChildSlot {
    const EMPTY: Self = Self {
        name: NameSpan::EMPTY,
        tagged_idx: 0,
    };

    #[inline]
    const fn dir(name: NameSpan, dir_id: u32) -> Self {
        Self {
            name,
            tagged_idx: dir_id | CHILD_IS_DIR_BIT,
        }
    }

    #[inline]
    const fn file(name: NameSpan, file_idx: u32) -> Self {
        Self {
            name,
            tagged_idx: file_idx,
        }
    }

    #[inline]
    const fn is_dir(self) -> bool {
        (self.tagged_idx & CHILD_IS_DIR_BIT) != 0
    }

    #[inline]
    const fn index(self) -> u32 {
        self.tagged_idx & CHILD_INDEX_MASK
    }
}

/// One child entry inside a resolved [`ArchiveDirView`].
#[derive(Debug, Clone, Copy)]
pub enum ArchiveDirChild<'a> {
    Dir { name: &'a str },
    File { file_idx: u32 },
}

/// Zero-copy borrowed view of one directory inside [`ArchiveTree`].
#[derive(Debug, Clone, Copy)]
pub struct ArchiveDirView<'a> {
    tree: &'a ArchiveTree,
    dir_id: u32,
}

impl<'a> ArchiveDirView<'a> {
    /// Reconstructs the canonical [`VfsPath`] of this directory on demand.
    pub fn canonical_path(&self) -> VfsPath {
        self.tree.materialize_path(self.dir_id, None)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.tree.dirs[self.dir_id as usize].children_len as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Iterates direct children in canonical UTF-8 lexicographic order (deduplicating any rare
    /// malformed-archive collision where both a directory and file share the exact same name).
    pub fn children(&self) -> impl Iterator<Item = ArchiveDirChild<'a>> + 'a {
        let slots = self.tree.dir_children(self.dir_id);
        let names = self.tree.names.as_str();
        let mut prev_name: Option<&'a str> = None;
        slots.iter().filter_map(move |&slot| {
            let name = slot.name.slice(names);
            if prev_name == Some(name) {
                return None;
            }
            prev_name = Some(name);
            if slot.is_dir() {
                Some(ArchiveDirChild::Dir { name })
            } else {
                Some(ArchiveDirChild::File {
                    file_idx: slot.index(),
                })
            }
        })
    }

    /// Materializes [`ArchiveEntryMeta`] for a file child yielded by [`Self::children`] using the
    /// already-computed `parent_path` (direct array index, zero hash lookups).
    pub fn file_meta(&self, file_idx: u32, parent_path: &VfsPath) -> VfsResult<ArchiveEntryMeta> {
        let f = &self.tree.files[file_idx as usize];
        let name = f.name.slice(&self.tree.names);
        let path = parent_path.join_segment(name)?;
        Ok(ArchiveEntryMeta {
            entry_id: f.entry_id,
            path,
            size: f.size,
            timestamps: f.timestamps,
            attrs: f.attrs.clone(),
            format_hint: f.format_hint,
        })
    }
}

type FoldedDirChildren = FxHashMap<String, Vec<ChildSlot>>;

/// Compact Arena-backed virtual directory tree built from any archive container.
pub struct ArchiveTree {
    names: String,
    files: Vec<FileNode>,
    dirs: Vec<DirNode>,
    children: Vec<ChildSlot>,
    /// On-demand per-directory case-fold cache populated strictly for large directories
    /// (`> LARGE_DIR_CI_THRESHOLD` children) that experience a case-insensitive lookup fallback.
    large_dir_ci: Mutex<FxHashMap<u32, Arc<FoldedDirChildren>>>,
}

impl fmt::Debug for ArchiveTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveTree")
            .field("entries", &self.files.len())
            .field("dirs", &self.dirs.len())
            .field("names_bytes", &self.names.len())
            .finish()
    }
}

impl Clone for ArchiveTree {
    fn clone(&self) -> Self {
        Self {
            names: self.names.clone(),
            files: self.files.clone(),
            dirs: self.dirs.clone(),
            children: self.children.clone(),
            large_dir_ci: Mutex::new(FxHashMap::default()),
        }
    }
}

#[inline]
fn seg_matches_ci(candidate: &str, query: &str, query_lower: &mut Option<String>) -> bool {
    if candidate.is_ascii() && query.is_ascii() {
        return candidate.eq_ignore_ascii_case(query);
    }
    let ql = query_lower.get_or_insert_with(|| query.to_lowercase());
    candidate.to_lowercase() == *ql
}

#[inline]
fn fx_hash_pair(parent_dir: u32, seg: &str) -> u64 {
    let mut h = FxHasher::default();
    parent_dir.hash(&mut h);
    seg.hash(&mut h);
    h.finish()
}

impl ArchiveTree {
    /// Exact heap footprint estimate (bytes) of this compact Arena tree.
    pub fn approx_bytes(&self) -> usize {
        self.names.capacity()
            + self.files.capacity() * std::mem::size_of::<FileNode>()
            + self.dirs.capacity() * std::mem::size_of::<DirNode>()
            + self.children.capacity() * std::mem::size_of::<ChildSlot>()
            + 256
    }

    #[inline]
    pub fn entry_count(&self) -> usize {
        self.files.len()
    }

    /// Iterates every active format-private `entry_id` retained in this tree after duplicate
    /// resolution.
    pub fn entry_ids(&self) -> impl Iterator<Item = usize> + '_ {
        self.files.iter().map(|f| f.entry_id)
    }

    #[inline]
    fn dir_children(&self, dir_id: u32) -> &[ChildSlot] {
        let d = self.dirs[dir_id as usize];
        let s = d.children_start as usize;
        let e = s + d.children_len as usize;
        &self.children[s..e]
    }

    fn materialize_path(&self, dir_id: u32, leaf: Option<NameSpan>) -> VfsPath {
        if dir_id == ROOT_DIR_ID && leaf.is_none() {
            return VfsPath::root();
        }
        let mut spans: Vec<NameSpan> = Vec::with_capacity(8);
        if let Some(l) = leaf {
            spans.push(l);
        }
        let mut cur = dir_id;
        while cur != ROOT_DIR_ID && cur != NO_PARENT_DIR {
            let d = self.dirs[cur as usize];
            spans.push(d.name);
            cur = d.parent_dir;
        }
        let total_len: usize = spans.iter().map(|s| s.len as usize).sum::<usize>()
            + spans.len().saturating_sub(1);
        let mut out = String::with_capacity(total_len);
        for (i, span) in spans.into_iter().rev().enumerate() {
            if i > 0 {
                out.push('/');
            }
            out.push_str(span.slice(&self.names));
        }
        VfsPathRef::from_canonical(&out)
            .expect("arena segments validated at insert")
            .to_owned_path()
    }

    fn materialize_file(&self, file_idx: u32) -> ArchiveEntryMeta {
        let f = &self.files[file_idx as usize];
        ArchiveEntryMeta {
            entry_id: f.entry_id,
            path: self.materialize_path(f.parent_dir, Some(f.name)),
            size: f.size,
            timestamps: f.timestamps,
            attrs: f.attrs.clone(),
            format_hint: f.format_hint,
        }
    }

    /// Exact binary search for child `seg` with kind `want_dir` inside `dir_id` (zero allocations).
    #[inline]
    fn find_child_exact(&self, dir_id: u32, seg: &str, want_dir: bool) -> Option<u32> {
        let slots = self.dir_children(dir_id);
        let idx = slots.partition_point(|s| s.name.slice(&self.names) < seg);
        for &slot in &slots[idx..] {
            if slot.name.slice(&self.names) != seg {
                break;
            }
            if slot.is_dir() == want_dir {
                return Some(slot.index());
            }
        }
        None
    }

    fn resolve_exact(&self, path: &str, want_dir: bool) -> Option<u32> {
        if path.is_empty() {
            return want_dir.then_some(ROOT_DIR_ID);
        }
        let mut cur_dir = ROOT_DIR_ID;
        let mut rest = path;
        while let Some(slash) = rest.find('/') {
            let seg = &rest[..slash];
            cur_dir = self.find_child_exact(cur_dir, seg, true)?;
            rest = &rest[slash + 1..];
        }
        self.find_child_exact(cur_dir, rest, want_dir)
    }

    fn large_dir_folded_index(&self, dir_id: u32) -> Arc<FoldedDirChildren> {
        {
            let guard = self.large_dir_ci.lock();
            if let Some(cached) = guard.get(&dir_id) {
                return Arc::clone(cached);
            }
        }
        let slots = self.dir_children(dir_id);
        // `slots` is sorted in UTF-8 lexicographic order, preserving deterministic first-wins on
        // case-colliding siblings (e.g. `Foo.txt` before `foo.txt`).
        let mut folded: FoldedDirChildren =
            FxHashMap::with_capacity_and_hasher(slots.len(), Default::default());
        for &slot in slots {
            folded
                .entry(slot.name.slice(&self.names).to_lowercase())
                .or_default()
                .push(slot);
        }
        let arc = Arc::new(folded);
        let mut guard = self.large_dir_ci.lock();
        Arc::clone(guard.entry(dir_id).or_insert(arc))
    }

    fn resolve_ci_rec(&self, dir_id: u32, rest: &str, want_dir: bool) -> Option<u32> {
        let (seg, tail) = match rest.find('/') {
            Some(idx) => (&rest[..idx], Some(&rest[idx + 1..])),
            None => (rest, None),
        };
        let need_dir = tail.is_some() || want_dir;
        let descend = |idx: u32| -> Option<u32> {
            match tail {
                None => Some(idx),
                Some(next_rest) => self.resolve_ci_rec(idx, next_rest, want_dir),
            }
        };
        let slots = self.dir_children(dir_id);

        if slots.len() <= LARGE_DIR_CI_THRESHOLD {
            let mut query_lower: Option<String> = None;
            for &slot in slots {
                if slot.is_dir() == need_dir
                    && seg_matches_ci(slot.name.slice(&self.names), seg, &mut query_lower)
                    && let Some(found) = descend(slot.index())
                {
                    return Some(found);
                }
            }
            return None;
        }

        let folded = self.large_dir_folded_index(dir_id);
        let seg_lower = seg.to_lowercase();
        folded
            .get(&seg_lower)?
            .iter()
            .copied()
            .filter(|slot| slot.is_dir() == need_dir)
            .find_map(|slot| descend(slot.index()))
    }

    /// Resolves a file entry by exact binary-search traversal first, falling back to zero-global-
    /// index case-insensitive segment traversal only when `case_insensitive` is `true`.
    pub fn get_entry(&self, path: &VfsPath, case_insensitive: bool) -> Option<ArchiveEntryMeta> {
        if path.is_root() {
            return None;
        }
        let s = path.as_ref().as_str();
        if let Some(file_idx) = self.resolve_exact(s, false) {
            return Some(self.materialize_file(file_idx));
        }
        if !case_insensitive {
            return None;
        }
        let file_idx = self.resolve_ci_rec(ROOT_DIR_ID, s, false)?;
        Some(self.materialize_file(file_idx))
    }

    /// Resolves a directory by exact binary-search traversal first, falling back to segment-by-
    /// segment case-insensitive traversal only when `case_insensitive` is `true`.
    pub fn get_dir(&self, path: &VfsPath, case_insensitive: bool) -> Option<ArchiveDirView<'_>> {
        let s = path.as_ref().as_str();
        if let Some(dir_id) = self.resolve_exact(s, true) {
            return Some(ArchiveDirView { tree: self, dir_id });
        }
        if !case_insensitive || path.is_root() {
            return None;
        }
        let dir_id = self.resolve_ci_rec(ROOT_DIR_ID, s, true)?;
        Some(ArchiveDirView { tree: self, dir_id })
    }
}

/// Validates a raw archive path (rejecting NUL, `..` Zip Slip, and Windows drive prefixes) without
/// allocating, returning the count of normalized non-empty path segments.
fn validate_raw_segments(raw_name: &str) -> VfsResult<usize> {
    if raw_name.as_bytes().contains(&0) {
        return Err(VfsError::corrupt_archive(format!(
            "Zip Slip or invalid path in archive: {raw_name}"
        )));
    }
    let mut count = 0usize;
    for seg in raw_name.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(VfsError::corrupt_archive(format!(
                "Zip Slip or invalid path in archive: {raw_name}"
            )));
        }
        if count == 0 {
            let b = seg.as_bytes();
            if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                return Err(VfsError::corrupt_archive(format!(
                    "Windows drive-letter prefix rejected in archive: {raw_name}"
                )));
            }
        }
        count += 1;
    }
    Ok(count)
}

#[inline]
fn clean_segments(raw_name: &str) -> impl Iterator<Item = &str> {
    raw_name
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
}

/// Shared Arena archive tree builder enforcing Zip Slip rejection, implicit intermediate directory
/// synthesis, and [`DuplicateEntryPolicy`] uniformly across all archive formats.
pub struct ArchiveTreeBuilder {
    dup_policy: DuplicateEntryPolicy,
    names: String,
    files: Vec<FileNode>,
    dirs: Vec<DirNode>,
    dir_table: HashTable<u32>,
    file_table: HashTable<u32>,
}

impl fmt::Debug for ArchiveTreeBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveTreeBuilder")
            .field("dup_policy", &self.dup_policy)
            .field("entries", &self.files.len())
            .field("dirs", &self.dirs.len())
            .field("names_bytes", &self.names.len())
            .finish()
    }
}

impl ArchiveTreeBuilder {
    pub fn new(dup_policy: DuplicateEntryPolicy) -> Self {
        Self::with_capacity(dup_policy, 0)
    }

    /// Creates a builder pre-sized for approximately `estimated_entries` files to avoid repeated
    /// reallocations and rehashes on large archives.
    pub fn with_capacity(dup_policy: DuplicateEntryPolicy, estimated_entries: usize) -> Self {
        let est_dirs = (estimated_entries / 8).max(16);
        let mut dirs = Vec::with_capacity(est_dirs);
        dirs.push(DirNode {
            parent_dir: NO_PARENT_DIR,
            name: NameSpan::EMPTY,
            children_start: 0,
            children_len: 0,
        });
        Self {
            dup_policy,
            names: String::with_capacity(estimated_entries.saturating_mul(16)),
            files: Vec::with_capacity(estimated_entries),
            dirs,
            dir_table: HashTable::with_capacity(est_dirs),
            file_table: HashTable::with_capacity(estimated_entries),
        }
    }

    #[inline]
    fn push_name(&mut self, seg: &str) -> VfsResult<NameSpan> {
        let start = u32::try_from(self.names.len())
            .map_err(|_| VfsError::corrupt_archive("archive name arena exceeds 4 GiB limit"))?;
        let len = u32::try_from(seg.len())
            .map_err(|_| VfsError::corrupt_archive("archive path segment exceeds 4 GiB limit"))?;
        if start.checked_add(len).is_none() {
            return Err(VfsError::corrupt_archive(
                "archive name arena exceeds 4 GiB limit",
            ));
        }
        self.names.push_str(seg);
        Ok(NameSpan { start, len })
    }

    #[inline]
    fn ensure_child_dir(&mut self, parent_dir: u32, seg: &str) -> VfsResult<u32> {
        let hash = fx_hash_pair(parent_dir, seg);
        let dirs = &self.dirs;
        let names = self.names.as_str();
        if let Some(&dir_id) = self.dir_table.find(hash, |&id| {
            let d = dirs[id as usize];
            d.parent_dir == parent_dir && d.name.slice(names) == seg
        }) {
            return Ok(dir_id);
        }

        let dir_id = u32::try_from(self.dirs.len())
            .ok()
            .filter(|&id| id < CHILD_IS_DIR_BIT)
            .ok_or_else(|| VfsError::corrupt_archive("archive directory count exceeds limit"))?;
        let name = self.push_name(seg)?;
        self.dirs.push(DirNode {
            parent_dir,
            name,
            children_start: 0,
            children_len: 0,
        });
        let dirs = &self.dirs;
        let names = self.names.as_str();
        self.dir_table.insert_unique(hash, dir_id, |&id| {
            let d = dirs[id as usize];
            fx_hash_pair(d.parent_dir, d.name.slice(names))
        });
        Ok(dir_id)
    }

    /// Inserts a directory entry from a raw archive path (validating against Zip Slip).
    pub fn insert_dir(&mut self, raw_name: &str) -> VfsResult<()> {
        let count = validate_raw_segments(raw_name)?;
        if count == 0 {
            return Ok(());
        }
        let mut cur_dir = ROOT_DIR_ID;
        for seg in clean_segments(raw_name) {
            cur_dir = self.ensure_child_dir(cur_dir, seg)?;
        }
        Ok(())
    }

    /// Inserts a file entry from a raw archive path, applying [`DuplicateEntryPolicy`].
    /// Returns `Ok(true)` when accepted, or `Ok(false)` when skipped (root or `FirstWins`).
    pub fn insert_file(
        &mut self,
        raw_name: &str,
        entry_id: usize,
        size: u64,
        timestamps: Timestamps,
    ) -> VfsResult<bool> {
        self.insert_file_full(raw_name, entry_id, size, timestamps, None, None)
    }

    /// Inserts a file entry with optional internal read-only [`NodeAttrs`].
    pub fn insert_file_with_attrs(
        &mut self,
        raw_name: &str,
        entry_id: usize,
        size: u64,
        timestamps: Timestamps,
        attrs: Option<NodeAttrs>,
    ) -> VfsResult<bool> {
        self.insert_file_full(raw_name, entry_id, size, timestamps, attrs, None)
    }

    /// Inserts a file entry with an outer-container `format_hint` (e.g. `Some("unity_assets")`).
    pub fn insert_file_with_format_hint(
        &mut self,
        raw_name: &str,
        entry_id: usize,
        size: u64,
        timestamps: Timestamps,
        format_hint: Option<&'static str>,
    ) -> VfsResult<bool> {
        self.insert_file_full(raw_name, entry_id, size, timestamps, None, format_hint)
    }

    fn insert_file_full(
        &mut self,
        raw_name: &str,
        entry_id: usize,
        size: u64,
        timestamps: Timestamps,
        attrs: Option<NodeAttrs>,
        format_hint: Option<&'static str>,
    ) -> VfsResult<bool> {
        let count = validate_raw_segments(raw_name)?;
        if count == 0 {
            return Ok(false);
        }

        let mut cur_dir = ROOT_DIR_ID;
        let mut iter = clean_segments(raw_name);
        for _ in 0..(count - 1) {
            let seg = iter.next().expect("validated segment count");
            cur_dir = self.ensure_child_dir(cur_dir, seg)?;
        }
        let leaf = iter.next().expect("validated leaf segment");

        let hash = fx_hash_pair(cur_dir, leaf);
        let files = &self.files;
        let names = self.names.as_str();
        if let Some(&existing_idx) = self.file_table.find(hash, |&idx| {
            let f = &files[idx as usize];
            f.parent_dir == cur_dir && f.name.slice(names) == leaf
        }) {
            match self.dup_policy {
                DuplicateEntryPolicy::FirstWins => return Ok(false),
                DuplicateEntryPolicy::Error => {
                    return Err(VfsError::corrupt_archive(format!(
                        "duplicate archive entry: {raw_name}"
                    )));
                }
                DuplicateEntryPolicy::LastWins => {
                    let slot = &mut self.files[existing_idx as usize];
                    slot.entry_id = entry_id;
                    slot.size = size;
                    slot.timestamps = timestamps;
                    slot.attrs = attrs;
                    slot.format_hint = format_hint;
                    return Ok(true);
                }
            }
        }

        let file_idx = u32::try_from(self.files.len())
            .ok()
            .filter(|&id| id < CHILD_IS_DIR_BIT)
            .ok_or_else(|| VfsError::corrupt_archive("archive file count exceeds limit"))?;
        let name = self.push_name(leaf)?;
        self.files.push(FileNode {
            parent_dir: cur_dir,
            name,
            entry_id,
            size,
            timestamps,
            attrs,
            format_hint,
        });
        let files = &self.files;
        let names = self.names.as_str();
        self.file_table.insert_unique(hash, file_idx, |&idx| {
            let f = &files[idx as usize];
            fx_hash_pair(f.parent_dir, f.name.slice(names))
        });
        Ok(true)
    }

    pub fn entry_count(&self) -> usize {
        self.files.len()
    }

    pub fn finish(mut self) -> ArchiveTree {
        // Release build-only dedup hash tables immediately before allocating the sorted child slab.
        drop(self.dir_table);
        drop(self.file_table);

        // Pass 1: count direct children per directory in place inside `DirNode.children_len`.
        for dir_id in 1..self.dirs.len() {
            let p = self.dirs[dir_id].parent_dir as usize;
            self.dirs[p].children_len += 1;
        }
        for f in &self.files {
            self.dirs[f.parent_dir as usize].children_len += 1;
        }

        // Pass 2: prefix-sum slice offsets and reset `children_len = 0` to act as scatter cursor.
        let mut offset = 0u32;
        for d in &mut self.dirs {
            d.children_start = offset;
            offset = offset.saturating_add(d.children_len);
            d.children_len = 0;
        }

        // Pass 3: scatter children into the contiguous slab; `children_len` returns to its final count.
        let mut children = vec![ChildSlot::EMPTY; offset as usize];
        for dir_id in 1..self.dirs.len() {
            let d = self.dirs[dir_id];
            let parent = &mut self.dirs[d.parent_dir as usize];
            let pos = (parent.children_start + parent.children_len) as usize;
            parent.children_len += 1;
            children[pos] = ChildSlot::dir(d.name, dir_id as u32);
        }
        for (file_idx, f) in self.files.iter().enumerate() {
            let parent = &mut self.dirs[f.parent_dir as usize];
            let pos = (parent.children_start + parent.children_len) as usize;
            parent.children_len += 1;
            children[pos] = ChildSlot::file(f.name, file_idx as u32);
        }

        let names = self.names.as_str();
        for d in &self.dirs {
            if d.children_len > 1 {
                let s = d.children_start as usize;
                let e = s + d.children_len as usize;
                children[s..e].sort_unstable_by(|a, b| {
                    a.name
                        .slice(names)
                        .cmp(b.name.slice(names))
                        .then_with(|| b.is_dir().cmp(&a.is_dir()))
                });
            }
        }

        ArchiveTree {
            names: self.names,
            files: self.files,
            dirs: self.dirs,
            children,
            large_dir_ci: Mutex::new(FxHashMap::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> VfsPath {
        VfsPath::parse_posix(s).unwrap()
    }

    #[test]
    fn case_insensitive_lookup_handles_collisions_unicode_and_large_dirs_without_global_index() {
        let mut builder = ArchiveTreeBuilder::with_capacity(DuplicateEntryPolicy::LastWins, 128);
        let ts = Timestamps::default();

        // Case-colliding directories & files (`Foo` sorts before `foo` in UTF-8 order).
        assert!(builder.insert_file("Foo/only_upper.txt", 1, 10, ts).unwrap());
        assert!(builder.insert_file("foo/only_lower.txt", 2, 20, ts).unwrap());
        assert!(builder.insert_file("Foo/Same.txt", 3, 30, ts).unwrap());
        assert!(builder.insert_file("foo/same.txt", 4, 40, ts).unwrap());
        // Non-ASCII Unicode case folding.
        assert!(builder.insert_file("Ümlaut/Café.TXT", 5, 50, ts).unwrap());
        // Large flat directory (> LARGE_DIR_CI_THRESHOLD = 64) exercising lazy per-dir folding.
        for i in 0..100usize {
            assert!(
                builder
                    .insert_file(&format!("BigDir/Item_{i:03}.Dat"), 100 + i, i as u64, ts)
                    .unwrap()
            );
        }

        let tree = builder.finish();

        // Exact matches always win even when a lexicographically earlier case-collision exists.
        let lower_exact = tree.get_entry(&p("foo/same.txt"), true).unwrap();
        assert_eq!(lower_exact.entry_id, 4);
        assert_eq!(lower_exact.path.as_ref().as_str(), "foo/same.txt");
        assert_eq!(tree.get_entry(&p("Foo/Same.txt"), true).unwrap().entry_id, 3);

        // Wrong-case lookup deterministically picks lexicographically first (`Foo/Same.txt`).
        let folded = tree.get_entry(&p("FOO/SAME.TXT"), true).unwrap();
        assert_eq!(folded.entry_id, 3);
        assert_eq!(folded.path.as_ref().as_str(), "Foo/Same.txt");

        // Backtracking across case-colliding parent directories finds `foo/only_lower.txt`.
        assert_eq!(
            tree.get_entry(&p("FOO/ONLY_LOWER.TXT"), true).unwrap().entry_id,
            2
        );
        assert_eq!(
            tree.get_entry(&p("foo/only_upper.txt"), true).unwrap().entry_id,
            1
        );

        // Directory views resolve case-insensitively and list children in sorted order.
        let dir_view = tree.get_dir(&p("ümlaut"), true).unwrap();
        assert_eq!(dir_view.canonical_path().as_ref().as_str(), "Ümlaut");
        assert_eq!(dir_view.len(), 1);

        // Missing file at root allocates no per-dir cache.
        assert!(tree.get_entry(&p("desktop.ini"), true).is_none());
        assert!(tree.large_dir_ci.lock().is_empty());

        // Non-ASCII case-insensitive lookup works cleanly.
        assert_eq!(
            tree.get_entry(&p("ümlaut/café.txt"), true).unwrap().entry_id,
            5
        );
        assert!(tree.get_entry(&p("ümlaut/café.txt"), false).is_none());

        // Large-dir lazy folding activates only when hit by CI fallback.
        assert_eq!(
            tree.get_entry(&p("bigdir/item_077.dat"), true).unwrap().entry_id,
            177
        );
        assert!(tree.get_entry(&p("bigdir/missing.dat"), true).is_none());
        assert_eq!(tree.large_dir_ci.lock().len(), 1);
    }

    #[test]
    fn duplicate_policies_and_zip_slip_guards_work_in_arena_builder() {
        let ts = Timestamps::default();

        let mut last = ArchiveTreeBuilder::new(DuplicateEntryPolicy::LastWins);
        assert!(last.insert_file("a/b.txt", 10, 100, ts).unwrap());
        assert!(last.insert_file("a\\b.txt", 20, 200, ts).unwrap());
        let t_last = last.finish();
        assert_eq!(t_last.entry_count(), 1);
        assert_eq!(t_last.get_entry(&p("a/b.txt"), false).unwrap().entry_id, 20);
        assert_eq!(t_last.entry_ids().collect::<Vec<_>>(), vec![20]);

        let mut first = ArchiveTreeBuilder::new(DuplicateEntryPolicy::FirstWins);
        assert!(first.insert_file("a/b.txt", 10, 100, ts).unwrap());
        assert!(!first.insert_file("a/b.txt", 20, 200, ts).unwrap());
        let t_first = first.finish();
        assert_eq!(t_first.get_entry(&p("a/b.txt"), false).unwrap().entry_id, 10);

        let mut err_b = ArchiveTreeBuilder::new(DuplicateEntryPolicy::Error);
        assert!(err_b.insert_file("a/b.txt", 10, 100, ts).unwrap());
        assert!(err_b.insert_file("a/b.txt", 20, 200, ts).is_err());

        assert!(err_b.insert_file("../evil.txt", 1, 1, ts).is_err());
        assert!(err_b.insert_file("C:/evil.txt", 1, 1, ts).is_err());
        assert!(err_b.insert_file("bad\0name", 1, 1, ts).is_err());
    }
}
