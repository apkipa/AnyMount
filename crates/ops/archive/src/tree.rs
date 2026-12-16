//! Normalized archive tree builder enforcing Zip Slip rejection, implicit directory synthesis,
//! and [`DuplicateEntryPolicy`] uniformly across all archive formats.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};

use anymount_core::{NodeAttrs, Timestamps, VfsError, VfsPath, VfsPathRef, VfsResult};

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

/// Normalized per-file metadata stored in [`ArchiveTree`].
#[derive(Debug, Clone)]
pub struct ArchiveEntryMeta {
    /// Format-private entry identifier (typically index into the format's record `Vec`).
    pub entry_id: usize,
    pub path: VfsPath,
    pub size: u64,
    pub timestamps: Timestamps,
    /// Optional internal read-only pipeline attributes (e.g. `cri.subkey`, `video.fps`).
    pub attrs: Option<NodeAttrs>,
}

/// Lazily populated lowercase path index for `CaseInsensitive` lookups.
#[derive(Debug, Clone)]
struct CaseFoldIndex {
    /// Folded lowercase `VfsPath::as_str()` -> canonical `VfsPath` in [`ArchiveTree::entries`].
    entries: HashMap<String, VfsPath>,
    /// Folded lowercase `VfsPath::as_str()` -> canonical `VfsPath` in [`ArchiveTree::dirs`].
    dirs: HashMap<String, VfsPath>,
}

/// Normalized virtual directory tree built from any archive container.
#[derive(Debug, Clone)]
pub struct ArchiveTree {
    pub entries: BTreeMap<VfsPath, ArchiveEntryMeta>,
    /// Implicit + explicit directory children map (`dir_path -> [(child_name, is_dir)]`).
    pub dirs: HashMap<VfsPath, BTreeMap<Arc<str>, bool>>,
    case_index: OnceLock<CaseFoldIndex>,
}

impl ArchiveTree {
    pub fn approx_bytes(&self) -> usize {
        self.entries.len() * 160 + self.dirs.len() * 64 + 256
    }

    fn case_index(&self) -> &CaseFoldIndex {
        self.case_index.get_or_init(|| {
            // `self.entries` is a `BTreeMap`, so iterating in key order deterministically chooses
            // the lexicographically first canonical path if an archive contains case-colliding
            // entries (e.g. `Foo.txt` and `foo.txt`).
            let mut entries = HashMap::with_capacity(self.entries.len());
            for path in self.entries.keys() {
                entries
                    .entry(path.as_ref().as_str().to_lowercase())
                    .or_insert_with(|| path.clone());
            }

            let mut dir_keys: Vec<&VfsPath> = self.dirs.keys().collect();
            dir_keys.sort();
            let mut dirs = HashMap::with_capacity(dir_keys.len());
            for path in dir_keys {
                dirs.entry(path.as_ref().as_str().to_lowercase())
                    .or_insert_with(|| path.clone());
            }

            CaseFoldIndex { entries, dirs }
        })
    }

    /// Resolves a file entry by exact match first, falling back to lowercase-folded lookup only
    /// when `case_insensitive` is `true`.
    pub fn get_entry(&self, path: &VfsPath, case_insensitive: bool) -> Option<&ArchiveEntryMeta> {
        if let Some(rec) = self.entries.get(path) {
            return Some(rec);
        }
        if !case_insensitive {
            return None;
        }
        let folded = path.as_ref().as_str().to_lowercase();
        let canonical = self.case_index().entries.get(&folded)?;
        self.entries.get(canonical)
    }

    /// Resolves a directory by exact match first, falling back to lowercase-folded lookup only
    /// when `case_insensitive` is `true`. Returns the canonical directory path and its children.
    pub fn get_dir(
        &self,
        path: &VfsPath,
        case_insensitive: bool,
    ) -> Option<(&VfsPath, &BTreeMap<Arc<str>, bool>)> {
        if let Some(pair) = self.dirs.get_key_value(path) {
            return Some(pair);
        }
        if !case_insensitive {
            return None;
        }
        let folded = path.as_ref().as_str().to_lowercase();
        let canonical = self.case_index().dirs.get(&folded)?;
        self.dirs.get_key_value(canonical)
    }
}

/// Shared archive tree builder enforcing Zip Slip rejection, implicit intermediate directory
/// synthesis, and [`DuplicateEntryPolicy`] uniformly across all archive formats.
#[derive(Debug)]
pub struct ArchiveTreeBuilder {
    dup_policy: DuplicateEntryPolicy,
    entries: BTreeMap<VfsPath, ArchiveEntryMeta>,
    dirs: HashMap<VfsPath, BTreeMap<Arc<str>, bool>>,
}

impl ArchiveTreeBuilder {
    pub fn new(dup_policy: DuplicateEntryPolicy) -> Self {
        let mut dirs = HashMap::new();
        dirs.insert(VfsPath::root(), BTreeMap::new());
        Self {
            dup_policy,
            entries: BTreeMap::new(),
            dirs,
        }
    }

    fn ensure_ancestors(&mut self, clean_path: &VfsPath) {
        for anc in clean_path.as_ref().ancestors_top_down() {
            let parent = anc.parent().unwrap_or(VfsPathRef::ROOT).to_owned_path();
            let seg: Arc<str> = Arc::from(anc.file_name().expect("non-root ancestor"));
            self.dirs.entry(parent).or_default().insert(seg, true);
            self.dirs.entry(anc.to_owned_path()).or_default();
        }
    }

    fn parse_safe_path(raw_name: &str) -> VfsResult<VfsPath> {
        let Ok(clean_path) = VfsPath::parse_win32(raw_name) else {
            return Err(VfsError::corrupt_archive(format!(
                "Zip Slip or invalid path in archive: {raw_name}"
            )));
        };
        if let Some(first) = clean_path.as_ref().segments().next() {
            let b = first.as_bytes();
            if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                return Err(VfsError::corrupt_archive(format!(
                    "Windows drive-letter prefix rejected in archive: {raw_name}"
                )));
            }
        }
        Ok(clean_path)
    }

    /// Inserts a directory entry from a raw archive path (validating against Zip Slip).
    pub fn insert_dir(&mut self, raw_name: &str) -> VfsResult<()> {
        let clean_path = Self::parse_safe_path(raw_name)?;
        if clean_path.is_root() {
            return Ok(());
        }
        self.ensure_ancestors(&clean_path);
        let parent = clean_path
            .as_ref()
            .parent()
            .unwrap_or(VfsPathRef::ROOT)
            .to_owned_path();
        let leaf_name: Arc<str> = Arc::from(clean_path.as_ref().file_name().expect("non-root"));
        self.dirs.entry(parent).or_default().insert(leaf_name, true);
        self.dirs.entry(clean_path).or_default();
        Ok(())
    }

    /// Inserts a file entry from a raw archive path, applying [`DuplicateEntryPolicy`].
    /// Returns `Ok(Some(clean_path))` when accepted, or `Ok(None)` when skipped (root or `FirstWins`).
    pub fn insert_file(
        &mut self,
        raw_name: &str,
        entry_id: usize,
        size: u64,
        timestamps: Timestamps,
    ) -> VfsResult<Option<VfsPath>> {
        self.insert_file_with_attrs(raw_name, entry_id, size, timestamps, None)
    }

    /// Inserts a file entry with optional internal read-only [`NodeAttrs`].
    pub fn insert_file_with_attrs(
        &mut self,
        raw_name: &str,
        entry_id: usize,
        size: u64,
        timestamps: Timestamps,
        attrs: Option<NodeAttrs>,
    ) -> VfsResult<Option<VfsPath>> {
        let clean_path = Self::parse_safe_path(raw_name)?;
        if clean_path.is_root() {
            return Ok(None);
        }

        if self.entries.contains_key(&clean_path) {
            match self.dup_policy {
                DuplicateEntryPolicy::FirstWins => return Ok(None),
                DuplicateEntryPolicy::Error => {
                    return Err(VfsError::corrupt_archive(format!(
                        "duplicate archive entry: {clean_path}"
                    )));
                }
                DuplicateEntryPolicy::LastWins => {}
            }
        }

        self.ensure_ancestors(&clean_path);
        let parent = clean_path
            .as_ref()
            .parent()
            .unwrap_or(VfsPathRef::ROOT)
            .to_owned_path();
        let leaf_name: Arc<str> = Arc::from(clean_path.as_ref().file_name().expect("non-root"));
        self.dirs
            .entry(parent)
            .or_default()
            .insert(leaf_name, false);
        self.entries.insert(
            clean_path.clone(),
            ArchiveEntryMeta {
                entry_id,
                path: clean_path.clone(),
                size,
                timestamps,
                attrs,
            },
        );
        Ok(Some(clean_path))
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub fn finish(self) -> ArchiveTree {
        ArchiveTree {
            entries: self.entries,
            dirs: self.dirs,
            case_index: OnceLock::new(),
        }
    }
}
