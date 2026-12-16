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

mod texture;
mod unity_assets;
mod unityfs;

use anymount_archive::{ArchiveRegistry, read_plan_blocking};
use anymount_core::{BlobPlan, IoCtx, VfsError, VfsErrorKind, VfsResult};

pub use unity_assets::UnityAssetsFormat;
pub use unityfs::UnityFsFormat;

/// Registers both `"unityfs"` (Layer 1) and `"unity_assets"` (Layer 2) drivers into `registry`.
pub fn register_formats(registry: &mut ArchiveRegistry) {
    registry.register(UnityFsFormat);
    registry.register(UnityAssetsFormat);
}

/// Reads exactly `len` bytes at `offset` from a [`BlobPlan`] synchronously (cancellation-aware).
pub(crate) fn read_exact_from_plan(
    plan: &BlobPlan,
    ctx: &IoCtx,
    offset: u64,
    len: usize,
    label: &str,
) -> VfsResult<Vec<u8>> {
    let mut raw = vec![0u8; len];
    let mut filled = 0usize;
    while filled < len {
        ctx.cancel.check()?;
        let n = read_plan_blocking(plan, ctx, offset + filled as u64, &mut raw[filled..]).map_err(
            |e| {
                if ctx.cancel.is_cancelled() {
                    VfsError::cancelled()
                } else {
                    VfsError::new(VfsErrorKind::Io, format!("{label} read failed: {e}"))
                }
            },
        )?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    if filled < len {
        return Err(VfsError::corrupt_archive(format!(
            "{label} truncated ({filled} < {len})"
        )));
    }
    Ok(raw)
}
