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

use std::io::{Read, Seek, SeekFrom};

use anymount_archive::{ArchiveRegistry, read_plan_blocking};
use anymount_core::{BlobPlan, IoCtx, VfsError, VfsErrorKind, VfsResult};

pub use unity_assets::UnityAssetsFormat;
pub use unityfs::UnityFsFormat;

/// Registers both `"unityfs"` (Layer 1) and `"unity_assets"` (Layer 2) drivers into `registry`.
pub fn register_formats(registry: &mut ArchiveRegistry) {
    registry.register(UnityFsFormat);
    registry.register(UnityAssetsFormat);
}

/// Rewrites non-standard Unity version strings (e.g. Unity China `2022.3.62f3c1`, Tuanjie
/// `2022.3.2t1`, experimental `2022.3.1e1`, or trailing newlines `2020.2.2f1\n2`) into a
/// `rabex`-parseable version string of the **exact same byte length**, preserving every header
/// byte offset and `align(4)` boundary inside `SerializedFile` and `UnityFS` metadata.
pub(crate) fn normalize_unity_version_same_len(raw: &[u8]) -> Option<Vec<u8>> {
    let s = std::str::from_utf8(raw).ok()?;
    let mut parts = s.splitn(3, '.');
    let major: u16 = parts.next()?.parse().ok()?;
    let minor: u16 = parts.next()?.parse().ok()?;
    let rest = parts.next()?;

    let build_end = rest.bytes().position(|b| !b.is_ascii_digit())?;
    if build_end == 0 {
        return None;
    }
    let build: u16 = rest[..build_end].parse().ok()?;
    let type_byte = *rest.as_bytes().get(build_end)?;
    if !type_byte.is_ascii_alphabetic() {
        return None;
    }
    let norm_type = match type_byte.to_ascii_lowercase() {
        b'a' => 'a',
        b'b' => 'b',
        b'p' => 'p',
        b'f' | b'c' | b'e' | b't' | b'x' => 'f',
        _ => return None,
    };

    let after_type = &rest[build_end + 1..];
    let num_end = after_type
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(after_type.len());
    let build_num: u8 = if num_end > 0 {
        after_type[..num_end].parse().ok()?
    } else {
        1
    };

    let core = format!("{major}.{minor}.{build}{norm_type}{build_num}");
    if core.len() > raw.len() {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len());
    out.extend_from_slice(core.as_bytes());
    if out.len() < raw.len() {
        out.push(b'-');
        let tail_start = out.len();
        for &b in &raw[tail_start..] {
            out.push(if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
                b
            } else {
                b'0'
            });
        }
    }
    debug_assert_eq!(out.len(), raw.len());
    Some(out)
}

/// Thin `Read + Seek` wrapper overlaying a small byte patch at `[patch_offset..]` without
/// shifting stream positions or copying the underlying file.
pub(crate) struct PatchedReadSeek<R> {
    inner: R,
    patch_offset: u64,
    patch: Vec<u8>,
}

impl<R> PatchedReadSeek<R> {
    pub(crate) fn new(inner: R, patch_offset: u64, patch: Vec<u8>) -> Self {
        Self {
            inner,
            patch_offset,
            patch,
        }
    }

    pub(crate) fn passthrough(inner: R) -> Self {
        Self {
            inner,
            patch_offset: 0,
            patch: Vec::new(),
        }
    }
}

impl<R: Read + Seek> Read for PatchedReadSeek<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.patch.is_empty() {
            return self.inner.read(buf);
        }
        let pos = self.inner.stream_position()?;
        let n = self.inner.read(buf)?;
        if n == 0 {
            return Ok(0);
        }
        let read_end = pos.saturating_add(n as u64);
        let patch_end = self.patch_offset.saturating_add(self.patch.len() as u64);
        let ov_start = pos.max(self.patch_offset);
        let ov_end = read_end.min(patch_end);
        if ov_start < ov_end {
            let dst_off = (ov_start - pos) as usize;
            let src_off = (ov_start - self.patch_offset) as usize;
            let len = (ov_end - ov_start) as usize;
            buf[dst_off..dst_off + len].copy_from_slice(&self.patch[src_off..src_off + len]);
        }
        Ok(n)
    }
}

impl<R: Seek> Seek for PatchedReadSeek<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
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
