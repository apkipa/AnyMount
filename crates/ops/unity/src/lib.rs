#![forbid(unsafe_code)]

//! Unity Layer 1 (`unityfs`: AssetBundle container) and Layer 2 (`unity_assets`: SerializedFile
//! object tree) pluggable [`anymount_archive::ArchiveFormat`] drivers for AnyMount `unpack`.
//!
//! Both formats are opt-in (`default_enabled() == false`) and composable in recursive `unpack`
//! pipelines (`formats = ["unityfs", "unity_assets"]`):
//! - `unityfs` unpacks `UnityFS\0` bundles with O(log B) block-indexed random access for
//!   uncompressed / LZ4 / LZ4HC storage blocks, `DecodedEntryCache` support for LZMA / UnityCN
//!   encrypted bundles, and zero-copy subranges for raw uncompressed entries.
//! - `unity_assets` unpacks Unity `SerializedFile` containers (`*.assets`, `CAB-*`, `level*`,
//!   `globalgamemanagers`) using embedded TPK fallback TypeTrees, projecting `TextAsset` directly
//!   as zero-copy `.txt`/`.bytes` slices, exposing `.meta.json` + zero-copy `.raw`/`.resource`
//!   data slices (including lazy companion `.resS`/`.resource` streams), and `_manifest.json`.

mod unity_assets;
mod unityfs;

use anymount_archive::ArchiveRegistry;

pub use unity_assets::UnityAssetsFormat;
pub use unityfs::UnityFsFormat;

/// Registers both `"unityfs"` (Layer 1) and `"unity_assets"` (Layer 2) drivers into `registry`.
pub fn register_formats(registry: &mut ArchiveRegistry) {
    registry.register(UnityFsFormat);
    registry.register(UnityAssetsFormat);
}
