//! Pluggable container driver traits (`ArchiveFormat`, `ArchiveToc`) and [`ArchiveRegistry`].

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anymount_core::{BlobFingerprint, BlobPlan, IoCtx, MaybeAsync, Timestamps, VfsResult};
use path_charset::{CharsetDetector, CharsetPolicy};

use crate::cache::DecodedEntryCache;
use crate::tree::{ArchiveEntryMeta, ArchiveTree, DuplicateEntryPolicy};

/// Parameters passed by [`crate::UnpackNode`] to [`ArchiveFormat::parse_toc`].
#[derive(Clone)]
pub struct ArchiveParseOpts {
    pub duplicate_policy: DuplicateEntryPolicy,
    pub encoding: CharsetPolicy,
    pub detector: Arc<dyn CharsetDetector>,
    pub password: Option<Arc<str>>,
    pub memory_limit_bytes: u64,
    pub solid_order_grace: Duration,
    pub decode_pool: Arc<DecodedEntryCache>,
}

impl fmt::Debug for ArchiveParseOpts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveParseOpts")
            .field("duplicate_policy", &self.duplicate_policy)
            .field("encoding", &self.encoding)
            .field("has_password", &self.password.is_some())
            .field("memory_limit_bytes", &self.memory_limit_bytes)
            .field("solid_order_grace", &self.solid_order_grace)
            .finish()
    }
}

/// Format-erased parsed archive Table of Contents cached inside [`crate::ArchivePool`].
pub trait ArchiveToc: Send + Sync + fmt::Debug {
    fn tree(&self) -> &ArchiveTree;
    fn approx_bytes(&self) -> usize;
    fn open_entry(
        self: Arc<Self>,
        entry: &ArchiveEntryMeta,
        archive_plan: BlobPlan,
        archive_size: u64,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<BlobPlan>>;
}

/// Source blob descriptor passed to [`ArchiveFormat::parse_toc`].
#[derive(Clone)]
pub struct ArchiveInput {
    pub plan: BlobPlan,
    pub name: Arc<str>,
    pub size: u64,
    pub fingerprint: BlobFingerprint,
    pub timestamps: Timestamps,
}

impl fmt::Debug for ArchiveInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveInput")
            .field("name", &self.name)
            .field("size", &self.size)
            .field("fingerprint", &self.fingerprint)
            .field("timestamps", &self.timestamps)
            .finish()
    }
}

/// Pluggable archive container codec (`BlobPlan -> ArchiveToc`).
///
/// Format drivers are registered into [`ArchiveRegistry`] and invoked by [`crate::UnpackNode`];
/// they are **not** VFS graph nodes (`FsNode`).
pub trait ArchiveFormat: Send + Sync + fmt::Debug {
    /// Canonical lowercase format ID (e.g. `"zip"`, `"7z"`, `"rar"`, `"script"`).
    fn id(&self) -> &str;

    /// Default archive filename suffixes (e.g. `vec![".zip".into()]`).
    fn default_suffixes(&self) -> Vec<String>;

    /// Fast magic-byte signature probe on up to the first 32 bytes of a blob.
    fn matches_magic(&self, header: &[u8]) -> bool;

    /// Returns `true` for container formats that legally allow arbitrary preamble bytes before
    /// archive metadata (e.g. SFX ZIP located via EOF EOCD).
    fn can_have_preamble(&self) -> bool {
        false
    }

    /// Stable 64-bit tag mixing format ID + format-relevant options so cache keys & downstream
    /// `transform_hash` invalidate whenever format parameters change.
    fn options_tag(&self, opts: &ArchiveParseOpts) -> u64;

    /// Parse the archive's Table of Contents from a random-access [`ArchiveInput`].
    fn parse_toc(
        &self,
        input: ArchiveInput,
        opts: &ArchiveParseOpts,
        ctx: &IoCtx,
    ) -> MaybeAsync<VfsResult<Arc<dyn ArchiveToc>>>;
}

/// Open registry of [`ArchiveFormat`] drivers used by [`crate::UnpackNode`] (`type = "unpack"`).
#[derive(Debug, Default, Clone)]
pub struct ArchiveRegistry {
    formats: BTreeMap<String, Arc<dyn ArchiveFormat>>,
}

impl ArchiveRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<F: ArchiveFormat + 'static>(&mut self, format: F) -> &mut Self {
        self.formats
            .insert(format.id().to_ascii_lowercase(), Arc::new(format));
        self
    }

    pub fn with_format<F: ArchiveFormat + 'static>(mut self, format: F) -> Self {
        self.register(format);
        self
    }

    pub fn get(&self, id: &str) -> Option<&Arc<dyn ArchiveFormat>> {
        self.formats.get(&id.to_ascii_lowercase())
    }

    pub fn format_ids(&self) -> Vec<&str> {
        self.formats.keys().map(String::as_str).collect()
    }

    pub fn all_formats(&self) -> Vec<Arc<dyn ArchiveFormat>> {
        self.formats.values().cloned().collect()
    }
}
