//! Shared archive engine (`UnpackNode`), pluggable container driver layer (`ArchiveFormat` /
//! `ArchiveRegistry`), normalized archive tree builder, streaming/solid decompression pools,
//! and unified bounded TOC + decoded-entry `moka` cache pools for AnyMount.
//!
//! Format drivers (`anymount-op-zip`, `anymount-op-7z`, `anymount-op-rar`, `anymount-op-script`,
//! or third-party crates) are **not** `FsNode`s; they implement [`ArchiveFormat`] and register
//! into [`ArchiveRegistry`]. A single fused [`UnpackNode`] (`type = "unpack"`) dispatches across
//! all enabled formats with magic-first detection, suffix-based zero-I/O directory projection,
//! optional header-magic detection for extensionless archives, shared cache budgets, and
//! arbitrary-order recursive archive nesting (e.g. `outer.7z/inner.zip/deep.rar/file.txt`).

pub const DEFAULT_TOC_BUDGET: usize = 256 * 1024 * 1024;
pub const DEFAULT_DECODE_BUDGET: usize = 128 * 1024 * 1024;
pub const DEFAULT_DECODE_MEMORY_LIMIT: u64 = 1024 * 1024 * 1024;
/// Default grace window (ms) for coalescing out-of-order overlapped mid-entry reads on solid
/// streams (covers microsecond-to-low-millisecond `CopyFileEx` / `block_cache` tile gaps without
/// penalizing genuine random seeks).
pub const DEFAULT_SOLID_ORDER_GRACE_MS: u64 = 3;
pub const MAX_SOLID_ORDER_GRACE_MS: u64 = 10_000;
pub const READ_AHEAD_BYTES: usize = 64 * 1024;
pub(crate) const MAX_SOLID_PREFETCH_BYTES: usize = 64 * 1024 * 1024;

mod cache;
#[cfg(feature = "flate")]
mod flate;
mod format;
#[cfg(feature = "graph")]
mod graph_binding;
mod stream;
mod tree;
mod unpack;

pub use cache::{
    ArchivePool, DecodedEntryCache, DecodedEntryKey, PasswordProbeCache, PasswordProbeKey,
    PasswordProbeState, ends_with_suffix, hash_encoding_tag, hash_password_tag,
};
#[cfg(feature = "flate")]
pub use cache::SeekIndexKey;
#[cfg(feature = "flate")]
pub use flate::{DeflateSeekIndex, FlateKind, FlateStreamReader, decompress_flate_bytes};
pub use format::{
    ArchiveFormat, ArchiveInput, ArchiveParseOpts, ArchiveRegistry, ArchiveToc, FormatOptionChoice,
    FormatOptionMap, FormatOptionSpec, PasswordList, SiblingBlob, SiblingDep, SiblingResolver,
    load_password_file, open_sibling_blocking, probe_password_pool, resolve_password_file_path,
    validate_sibling_name,
};
#[cfg(feature = "graph")]
pub use graph_binding::{duplicate_entry_param_descriptor, register, register_with_home};
pub use stream::{
    BlobPlanReadSeek, ChannelStreamReader, ChannelStreamWriter, SolidStreamPool,
    SolidStreamSegment, read_plan_blocking, slice_bytes,
};
pub use tree::{
    ArchiveDirChild, ArchiveDirView, ArchiveEntryMeta, ArchiveTree, ArchiveTreeBuilder, DetectMode,
    DuplicateEntryPolicy,
};
pub use unpack::{UnpackNode, UnpackPolicy, UnpackPolicyPatch};
