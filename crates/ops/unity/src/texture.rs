//! Lazy `Texture2D` -> `.bmp` decoder for Unity `SerializedFile` assets (`#![forbid(unsafe_code)]`).
//!
//! Why BMP works especially well in a declarative VFS:
//! - Exact final byte size is computed in `O(1)` from `(width, height, format)` during `parse_toc`
//!   (zero pixel decoding and zero `.resS` I/O on `ls` / `stat`!).
//! - Standard BMP (`biHeight > 0`) is natively bottom-up — matching Unity `Texture2D`'s OpenGL
//!   row 0 = bottom convention with **zero vertical flip**.
//! - `texture2ddecoder`'s `u32` output is `[B, G, R, A]` little-endian — matching 32-bit BMP's
//!   native channel layout directly.
//! - Pixel format automatically selects the cleanest BMP representation:
//!   - Opaque formats (`RGB24`, `DXT1`, `BC6H`, `ETC_RGB`, ...) -> 24-bit BGR BMP (`54 B` header).
//!   - Single-channel formats (`Alpha8`, `R8`, `R16`, `BC4`, `EAC_R`) -> 8-bit grayscale palette
//!     BMP (`1078 B` header, 4x smaller and crisp for font atlases).
//!   - Alpha formats (`RGBA32`, `DXT5`, `BC7`, `ASTC`, `ETC2_RGBA8`, ...) -> 32-bit BGRA BMP
//!     (`122 B` `BITMAPV4HEADER` with `BI_BITFIELDS` + explicit RGBA masks + `LCS_sRGB`).
//! - Linear uncompressed & block-compressed textures decode lazily by block-row bands (constant
//!   ~256–512 KiB hot-band RAM even for 4096x4096 BC7); Crunch / PVRTC / Switch Tegra-swizzled
//!   textures decode mip 0 on demand into `DecodedEntryCache`.

use std::sync::Arc;

use anymount_archive::{DecodedEntryCache, DecodedEntryKey};
use anymount_core::{
    BlobPlan, BlobReader, Bytes, IoCtx, LogicalRange, MaybeAsync, ReadIntoOut, VfsError,
    VfsErrorKind, VfsResult,
};
use parking_lot::Mutex;
use tegra_swizzle::BlockHeight;

use crate::read_exact_from_plan;

/// Safety cap on decoded texture dimensions (16K x 16K).
const MAX_TEXTURE_DIM: u32 = 16_384;
/// Target decoded hot-band size (~256 KiB) for streaming row-band reads.
const TARGET_BAND_BYTES: usize = 256 * 1024;
/// Unity `BuildTarget::Switch` enum value.
pub(crate) const UNITY_PLATFORM_SWITCH: i32 = 38;

/// BMP output layout chosen automatically from `m_TextureFormat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BmpKind {
    /// 8-bit indexed grayscale (`54 B` info header + `1024 B` grayscale palette = `1078 B`).
    Gray8,
    /// 24-bit opaque BGR (`54 B` `BITMAPINFOHEADER`).
    Bgr24,
    /// 32-bit BGRA with explicit alpha masks (`122 B` `BITMAPV4HEADER`, `BI_BITFIELDS`).
    Bgra32,
}

impl BmpKind {
    #[inline]
    pub(crate) const fn header_len(self) -> usize {
        match self {
            Self::Gray8 => 14 + 40 + 256 * 4,
            Self::Bgr24 => 14 + 40,
            Self::Bgra32 => 14 + 108,
        }
    }

    #[inline]
    pub(crate) const fn row_stride(self, width: u32) -> usize {
        let raw = match self {
            Self::Gray8 => width as usize,
            Self::Bgr24 => (width as usize) * 3,
            Self::Bgra32 => (width as usize) * 4,
        };
        (raw + 3) & !3
    }
}

/// Supported Unity `TextureFormat` variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnityTexFormat {
    // Single-channel -> Gray8 BMP
    Alpha8,
    R8,
    R16,
    Bc4,
    EacR,
    EacRSigned,

    // Opaque -> Bgr24 BMP
    Rgb24,
    Rgb565,
    Dxt1,
    Bc6h,
    Dxt1Crunched,
    EtcRgb4,
    EtcRgb4Crunched,
    Etc2Rgb,
    AtcRgb4,
    PvrtcRgb2,
    PvrtcRgb4,
    AstcRgb(u8, u8),

    // Alpha-bearing -> Bgra32 BMP
    Rgba32,
    Argb32,
    Bgra32,
    Rgba4444,
    RgbaHalf,
    RgbaFloat,
    Dxt5,
    Bc5,
    Bc7,
    Dxt5Crunched,
    Etc2Rgba1,
    Etc2Rgba8,
    Etc2Rgba8Crunched,
    EacRg,
    EacRgSigned,
    AtcRgba8,
    PvrtcRgba2,
    PvrtcRgba4,
    AstcRgba(u8, u8),
}

impl UnityTexFormat {
    pub(crate) const fn from_unity_id(id: i32) -> Option<Self> {
        Some(match id {
            1 => Self::Alpha8,
            3 => Self::Rgb24,
            4 => Self::Rgba32,
            5 => Self::Argb32,
            7 => Self::Rgb565,
            9 => Self::R16,
            10 => Self::Dxt1,
            12 => Self::Dxt5,
            13 => Self::Rgba4444,
            14 => Self::Bgra32,
            17 => Self::RgbaHalf,
            20 => Self::RgbaFloat,
            24 => Self::Bc6h,
            25 => Self::Bc7,
            26 => Self::Bc4,
            27 => Self::Bc5,
            28 => Self::Dxt1Crunched,
            29 => Self::Dxt5Crunched,
            30 => Self::PvrtcRgb2,
            31 => Self::PvrtcRgba2,
            32 => Self::PvrtcRgb4,
            33 => Self::PvrtcRgba4,
            34 => Self::EtcRgb4,
            35 => Self::AtcRgb4,
            36 => Self::AtcRgba8,
            41 => Self::EacR,
            42 => Self::EacRSigned,
            43 => Self::EacRg,
            44 => Self::EacRgSigned,
            45 => Self::Etc2Rgb,
            46 => Self::Etc2Rgba1,
            47 => Self::Etc2Rgba8,
            48 => Self::AstcRgb(4, 4),
            49 => Self::AstcRgb(5, 5),
            50 => Self::AstcRgb(6, 6),
            51 => Self::AstcRgb(8, 8),
            52 => Self::AstcRgb(10, 10),
            53 => Self::AstcRgb(12, 12),
            54 | 66 => Self::AstcRgba(4, 4),
            55 | 67 => Self::AstcRgba(5, 5),
            56 | 68 => Self::AstcRgba(6, 6),
            57 | 69 => Self::AstcRgba(8, 8),
            58 | 70 => Self::AstcRgba(10, 10),
            59 | 71 => Self::AstcRgba(12, 12),
            63 => Self::R8,
            64 => Self::EtcRgb4Crunched,
            65 => Self::Etc2Rgba8Crunched,
            _ => return None,
        })
    }

    pub(crate) const fn bmp_kind(self) -> BmpKind {
        match self {
            Self::Alpha8
            | Self::R8
            | Self::R16
            | Self::Bc4
            | Self::EacR
            | Self::EacRSigned => BmpKind::Gray8,
            Self::Rgb24
            | Self::Rgb565
            | Self::Dxt1
            | Self::Bc6h
            | Self::Dxt1Crunched
            | Self::EtcRgb4
            | Self::EtcRgb4Crunched
            | Self::Etc2Rgb
            | Self::AtcRgb4
            | Self::PvrtcRgb2
            | Self::PvrtcRgb4
            | Self::AstcRgb(_, _) => BmpKind::Bgr24,
            Self::Rgba32
            | Self::Argb32
            | Self::Bgra32
            | Self::Rgba4444
            | Self::RgbaHalf
            | Self::RgbaFloat
            | Self::Dxt5
            | Self::Bc5
            | Self::Bc7
            | Self::Dxt5Crunched
            | Self::Etc2Rgba1
            | Self::Etc2Rgba8
            | Self::Etc2Rgba8Crunched
            | Self::EacRg
            | Self::EacRgSigned
            | Self::AtcRgba8
            | Self::PvrtcRgba2
            | Self::PvrtcRgba4
            | Self::AstcRgba(_, _) => BmpKind::Bgra32,
        }
    }

    /// Block geometry `(block_w, block_h, bytes_per_block)` for linear block / pixel formats.
    /// Returns `None` for container/non-band formats (Crunch, PVRTC).
    const fn linear_layout(self) -> Option<(u32, u32, usize)> {
        Some(match self {
            Self::Alpha8 | Self::R8 => (1, 1, 1),
            Self::R16 | Self::Rgb565 | Self::Rgba4444 => (1, 1, 2),
            Self::Rgb24 => (1, 1, 3),
            Self::Rgba32 | Self::Argb32 | Self::Bgra32 => (1, 1, 4),
            Self::RgbaHalf => (1, 1, 8),
            Self::RgbaFloat => (1, 1, 16),
            Self::Dxt1
            | Self::Bc4
            | Self::EtcRgb4
            | Self::AtcRgb4
            | Self::EacR
            | Self::EacRSigned
            | Self::Etc2Rgb
            | Self::Etc2Rgba1 => (4, 4, 8),
            Self::Dxt5
            | Self::Bc5
            | Self::Bc6h
            | Self::Bc7
            | Self::AtcRgba8
            | Self::EacRg
            | Self::EacRgSigned
            | Self::Etc2Rgba8 => (4, 4, 16),
            Self::AstcRgb(bw, bh) | Self::AstcRgba(bw, bh) => (bw as u32, bh as u32, 16),
            Self::Dxt1Crunched
            | Self::Dxt5Crunched
            | Self::EtcRgb4Crunched
            | Self::Etc2Rgba8Crunched
            | Self::PvrtcRgb2
            | Self::PvrtcRgba2
            | Self::PvrtcRgb4
            | Self::PvrtcRgba4 => return None,
        })
    }

    const fn is_crunched(self) -> bool {
        matches!(
            self,
            Self::Dxt1Crunched
                | Self::Dxt5Crunched
                | Self::EtcRgb4Crunched
                | Self::Etc2Rgba8Crunched
        )
    }

    /// Minimum raw source bytes required for mip level 0.
    pub(crate) fn min_mip0_bytes(self, width: u32, height: u32) -> Option<u64> {
        if let Some((bw, bh, bpb)) = self.linear_layout() {
            let bx = width.div_ceil(bw) as u64;
            let by = height.div_ceil(bh) as u64;
            bx.checked_mul(by)?.checked_mul(bpb as u64)
        } else if self.is_crunched() {
            Some(64) // Crunch header minimum
        } else {
            // PVRTC 2bpp / 4bpp minimum sizes
            let (min_w, min_h, bpp) = match self {
                Self::PvrtcRgb2 | Self::PvrtcRgba2 => (16u64, 8u64, 2u64),
                Self::PvrtcRgb4 | Self::PvrtcRgba4 => (8u64, 8u64, 4u64),
                _ => return None,
            };
            let pw = (width as u64).max(min_w);
            let ph = (height as u64).max(min_h);
            Some((pw * ph * bpp) / 8)
        }
    }
}

/// Compact TOC descriptor for a `Texture2D` projected as `.bmp` (~16 bytes in memory).
#[derive(Debug, Clone, Copy)]
pub(crate) struct UnityTextureBmpSpec {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: UnityTexFormat,
    /// Optional Switch Tegra `block_height` (GOBs per block Y) parsed from `m_PlatformBlob`.
    pub(crate) tegra_block_height_log2: Option<u8>,
}

impl UnityTextureBmpSpec {
    pub(crate) fn try_new(
        width: u32,
        height: u32,
        unity_format_id: i32,
        raw_blob_len: u64,
        target_platform: i32,
        platform_blob: Option<&[u8]>,
    ) -> Option<Self> {
        if width == 0 || height == 0 || width > MAX_TEXTURE_DIM || height > MAX_TEXTURE_DIM {
            return None;
        }
        let format = UnityTexFormat::from_unity_id(unity_format_id)?;

        let tegra_block_height_log2 = if target_platform == UNITY_PLATFORM_SWITCH
            && let Some(pb) = platform_blob
            && pb.len() >= 12
            && !format.is_crunched()
        {
            let log2 = u32::from_le_bytes([pb[8], pb[9], pb[10], pb[11]]);
            if log2 <= 5 {
                Some(log2 as u8)
            } else {
                None
            }
        } else {
            None
        };

        let min_bytes = format.min_mip0_bytes(width, height)?;
        if raw_blob_len < min_bytes {
            return None;
        }
        let spec = Self {
            width,
            height,
            format,
            tegra_block_height_log2,
        };
        // Guard BMP 32-bit `bfSize` limit (< 4 GiB)
        if spec.bmp_file_size() > u32::MAX as u64 {
            return None;
        }
        Some(spec)
    }

    #[inline]
    pub(crate) fn bmp_kind(&self) -> BmpKind {
        self.format.bmp_kind()
    }

    #[inline]
    pub(crate) fn bmp_file_size(&self) -> u64 {
        let kind = self.bmp_kind();
        let stride = kind.row_stride(self.width) as u64;
        (kind.header_len() as u64).saturating_add(stride.saturating_mul(self.height as u64))
    }

    #[inline]
    pub(crate) fn supports_streaming_bands(&self) -> bool {
        self.tegra_block_height_log2.is_none() && self.format.linear_layout().is_some()
    }
}

/// Synthesizes the exact BMP header (`54`, `122`, or `1078` bytes) with `biHeight = +height`
/// (standard bottom-up BMP, matching Unity `Texture2D`'s row 0 = bottom layout directly).
pub(crate) fn build_bmp_header(width: u32, height: u32, kind: BmpKind) -> Bytes {
    let header_len = kind.header_len();
    let stride = kind.row_stride(width) as u32;
    let image_bytes = stride.saturating_mul(height);
    let file_size = (header_len as u32).saturating_add(image_bytes);

    let mut hdr = Vec::with_capacity(header_len);
    // 14-byte BITMAPFILEHEADER
    hdr.extend_from_slice(b"BM");
    hdr.extend_from_slice(&file_size.to_le_bytes());
    hdr.extend_from_slice(&0u32.to_le_bytes()); // reserved
    hdr.extend_from_slice(&(header_len as u32).to_le_bytes()); // bfOffBits

    match kind {
        BmpKind::Gray8 | BmpKind::Bgr24 => {
            let bpp: u16 = if kind == BmpKind::Gray8 { 8 } else { 24 };
            let colors: u32 = if kind == BmpKind::Gray8 { 256 } else { 0 };
            // 40-byte BITMAPINFOHEADER
            hdr.extend_from_slice(&40u32.to_le_bytes());
            hdr.extend_from_slice(&(width as i32).to_le_bytes());
            hdr.extend_from_slice(&(height as i32).to_le_bytes()); // positive = bottom-up
            hdr.extend_from_slice(&1u16.to_le_bytes()); // planes
            hdr.extend_from_slice(&bpp.to_le_bytes());
            hdr.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
            hdr.extend_from_slice(&image_bytes.to_le_bytes());
            hdr.extend_from_slice(&2835i32.to_le_bytes()); // 72 DPI X
            hdr.extend_from_slice(&2835i32.to_le_bytes()); // 72 DPI Y
            hdr.extend_from_slice(&colors.to_le_bytes());
            hdr.extend_from_slice(&colors.to_le_bytes());
            if kind == BmpKind::Gray8 {
                for i in 0..=255u8 {
                    hdr.extend_from_slice(&[i, i, i, 0]);
                }
            }
        }
        BmpKind::Bgra32 => {
            // 108-byte BITMAPV4HEADER (BI_BITFIELDS + explicit RGBA masks + LCS_sRGB)
            hdr.extend_from_slice(&108u32.to_le_bytes());
            hdr.extend_from_slice(&(width as i32).to_le_bytes());
            hdr.extend_from_slice(&(height as i32).to_le_bytes()); // positive = bottom-up
            hdr.extend_from_slice(&1u16.to_le_bytes()); // planes
            hdr.extend_from_slice(&32u16.to_le_bytes());
            hdr.extend_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
            hdr.extend_from_slice(&image_bytes.to_le_bytes());
            hdr.extend_from_slice(&2835i32.to_le_bytes());
            hdr.extend_from_slice(&2835i32.to_le_bytes());
            hdr.extend_from_slice(&0u32.to_le_bytes()); // clrUsed
            hdr.extend_from_slice(&0u32.to_le_bytes()); // clrImportant
            hdr.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // R mask
            hdr.extend_from_slice(&0x0000_FF00u32.to_le_bytes()); // G mask
            hdr.extend_from_slice(&0x0000_00FFu32.to_le_bytes()); // B mask
            hdr.extend_from_slice(&0xFF00_0000u32.to_le_bytes()); // A mask
            hdr.extend_from_slice(&0x7352_4742u32.to_le_bytes()); // LCS_sRGB ("BGRs")
            hdr.resize(header_len, 0); // CIEXYZTRIPLE (36B) + GammaRGB (12B)
        }
    }
    debug_assert_eq!(hdr.len(), header_len);
    Bytes::from(hdr)
}

#[inline]
fn f16_to_u8(bits: u16) -> u8 {
    let sign = (bits >> 15) & 1;
    let exp = ((bits >> 10) & 0x1F) as i32;
    let frac = (bits & 0x03FF) as u32;
    if sign != 0 || (exp == 0 && frac == 0) {
        return 0;
    }
    let val = if exp == 31 {
        if frac == 0 { 1.0 } else { 0.0 }
    } else if exp == 0 {
        (frac as f32) * (1.0 / (1 << 24) as f32)
    } else {
        (1.0 + (frac as f32) / 1024.0) * 2.0f32.powi(exp - 15)
    };
    (val.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

#[inline]
fn f32_to_u8(v: f32) -> u8 {
    if v.is_nan() {
        0
    } else {
        (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
    }
}

/// Decodes a single compressed block into `out_u32` (at least `bw * bh` elements of `[B, G, R, A]` LE).
fn decode_single_block(fmt: UnityTexFormat, block: &[u8], out_u32: &mut [u32]) -> VfsResult<()> {
    match fmt {
        UnityTexFormat::Dxt1 => texture2ddecoder::decode_bc1_block(block, out_u32),
        UnityTexFormat::Dxt5 => texture2ddecoder::decode_bc3_block(block, out_u32),
        UnityTexFormat::Bc4 => {
            out_u32.fill(0xFF00_0000);
            texture2ddecoder::decode_bc4_block(block, out_u32);
        }
        UnityTexFormat::Bc5 => {
            out_u32.fill(0xFF00_0000);
            texture2ddecoder::decode_bc5_block(block, out_u32);
        }
        UnityTexFormat::Bc6h => texture2ddecoder::decode_bc6_block_unsigned(block, out_u32),
        UnityTexFormat::Bc7 => texture2ddecoder::decode_bc7_block(block, out_u32),
        UnityTexFormat::EtcRgb4 => texture2ddecoder::decode_etc1_block(block, out_u32),
        UnityTexFormat::Etc2Rgb => texture2ddecoder::decode_etc2_rgb_block(block, out_u32),
        UnityTexFormat::Etc2Rgba1 => texture2ddecoder::decode_etc2_rgba1_block(block, out_u32),
        UnityTexFormat::Etc2Rgba8 => texture2ddecoder::decode_etc2_rgba8_block(block, out_u32),
        UnityTexFormat::EacR => {
            out_u32.fill(0xFF00_0000);
            texture2ddecoder::decode_eacr_block(block, out_u32);
        }
        UnityTexFormat::EacRSigned => {
            out_u32.fill(0xFF00_0000);
            texture2ddecoder::decode_eacr_signed_block(block, out_u32);
        }
        UnityTexFormat::EacRg => {
            out_u32.fill(0xFF00_0000);
            texture2ddecoder::decode_eacrg_block(block, out_u32);
        }
        UnityTexFormat::EacRgSigned => {
            out_u32.fill(0xFF00_0000);
            texture2ddecoder::decode_eacrg_signed_block(block, out_u32);
        }
        UnityTexFormat::AtcRgb4 => texture2ddecoder::decode_atc_rgb4_block(block, out_u32),
        UnityTexFormat::AtcRgba8 => texture2ddecoder::decode_atc_rgba8_block(block, out_u32),
        UnityTexFormat::AstcRgb(bw, bh) | UnityTexFormat::AstcRgba(bw, bh) => {
            texture2ddecoder::decode_astc_block(block, bw as usize, bh as usize, out_u32);
        }
        other => {
            return Err(VfsError::corrupt_archive(format!(
                "unsupported block format {other:?}"
            )));
        }
    }
    Ok(())
}

/// Converts a decoded `u32` (`[B, G, R, A]` LE) scanline segment into BMP row bytes (`dst`).
#[inline]
fn write_u32_pixels_to_bmp_row(kind: BmpKind, src: &[u32], dst: &mut [u8]) {
    match kind {
        BmpKind::Gray8 => {
            for (i, &px) in src.iter().enumerate() {
                // Red channel (byte 2 in [B, G, R, A] LE) carries BC4/EAC_R intensity.
                dst[i] = ((px >> 16) & 0xFF) as u8;
            }
        }
        BmpKind::Bgr24 => {
            for (i, &px) in src.iter().enumerate() {
                let [b, g, r, _] = px.to_le_bytes();
                let off = i * 3;
                dst[off] = b;
                dst[off + 1] = g;
                dst[off + 2] = r;
            }
        }
        BmpKind::Bgra32 => {
            for (i, &px) in src.iter().enumerate() {
                let off = i * 4;
                dst[off..off + 4].copy_from_slice(&px.to_le_bytes());
            }
        }
    }
}

/// Decodes a linear contiguous slice of `row_count` pixel rows (starting at `start_row`) for
/// uncompressed or block-compressed formats into BMP row-strided bytes.
fn decode_linear_rows(
    fmt: UnityTexFormat,
    width: usize,
    total_height: usize,
    start_row: usize,
    row_count: usize,
    raw_src: &[u8],
) -> VfsResult<Vec<u8>> {
    let kind = fmt.bmp_kind();
    let stride = kind.row_stride(width as u32);
    let mut out = vec![0u8; stride * row_count];
    let (bw_u, bh_u, bpb) = fmt
        .linear_layout()
        .ok_or_else(|| VfsError::corrupt_archive("format has no linear block layout"))?;
    let (bw, bh) = (bw_u as usize, bh_u as usize);

    // 1. Uncompressed pixel-row formats (`bw == 1 && bh == 1`)
    if bw == 1 && bh == 1 {
        let src_row_bytes = width * bpb;
        for r in 0..row_count {
            let srow = &raw_src[r * src_row_bytes..(r + 1) * src_row_bytes];
            let drow = &mut out[r * stride..r * stride + stride];
            match fmt {
                UnityTexFormat::Alpha8 | UnityTexFormat::R8 => {
                    drow[..width].copy_from_slice(srow);
                }
                UnityTexFormat::R16 => {
                    for x in 0..width {
                        drow[x] = srow[x * 2 + 1]; // high byte of LE u16
                    }
                }
                UnityTexFormat::Rgb24 => {
                    for x in 0..width {
                        let so = x * 3;
                        drow[so] = srow[so + 2]; // B
                        drow[so + 1] = srow[so + 1]; // G
                        drow[so + 2] = srow[so]; // R
                    }
                }
                UnityTexFormat::Rgb565 => {
                    for x in 0..width {
                        let v = u16::from_le_bytes([srow[x * 2], srow[x * 2 + 1]]);
                        let r8 = (((v >> 11) & 0x1F) * 255 / 31) as u8;
                        let g8 = (((v >> 5) & 0x3F) * 255 / 63) as u8;
                        let b8 = ((v & 0x1F) * 255 / 31) as u8;
                        let doff = x * 3;
                        drow[doff] = b8;
                        drow[doff + 1] = g8;
                        drow[doff + 2] = r8;
                    }
                }
                UnityTexFormat::Rgba32 => {
                    for x in 0..width {
                        let o = x * 4;
                        drow[o] = srow[o + 2]; // B
                        drow[o + 1] = srow[o + 1]; // G
                        drow[o + 2] = srow[o]; // R
                        drow[o + 3] = srow[o + 3]; // A
                    }
                }
                UnityTexFormat::Argb32 => {
                    for x in 0..width {
                        let o = x * 4;
                        drow[o] = srow[o + 3]; // B
                        drow[o + 1] = srow[o + 2]; // G
                        drow[o + 2] = srow[o + 1]; // R
                        drow[o + 3] = srow[o]; // A
                    }
                }
                UnityTexFormat::Bgra32 => {
                    drow[..width * 4].copy_from_slice(srow);
                }
                UnityTexFormat::Rgba4444 => {
                    for x in 0..width {
                        let v = u16::from_le_bytes([srow[x * 2], srow[x * 2 + 1]]);
                        let r4 = ((v >> 12) & 0xF) as u8;
                        let g4 = ((v >> 8) & 0xF) as u8;
                        let b4 = ((v >> 4) & 0xF) as u8;
                        let a4 = (v & 0xF) as u8;
                        let o = x * 4;
                        drow[o] = (b4 << 4) | b4;
                        drow[o + 1] = (g4 << 4) | g4;
                        drow[o + 2] = (r4 << 4) | r4;
                        drow[o + 3] = (a4 << 4) | a4;
                    }
                }
                UnityTexFormat::RgbaHalf => {
                    for x in 0..width {
                        let so = x * 8;
                        let r = f16_to_u8(u16::from_le_bytes([srow[so], srow[so + 1]]));
                        let g = f16_to_u8(u16::from_le_bytes([srow[so + 2], srow[so + 3]]));
                        let b = f16_to_u8(u16::from_le_bytes([srow[so + 4], srow[so + 5]]));
                        let a = f16_to_u8(u16::from_le_bytes([srow[so + 6], srow[so + 7]]));
                        let doff = x * 4;
                        drow[doff] = b;
                        drow[doff + 1] = g;
                        drow[doff + 2] = r;
                        drow[doff + 3] = a;
                    }
                }
                UnityTexFormat::RgbaFloat => {
                    for x in 0..width {
                        let so = x * 16;
                        let r = f32_to_u8(f32::from_le_bytes([
                            srow[so],
                            srow[so + 1],
                            srow[so + 2],
                            srow[so + 3],
                        ]));
                        let g = f32_to_u8(f32::from_le_bytes([
                            srow[so + 4],
                            srow[so + 5],
                            srow[so + 6],
                            srow[so + 7],
                        ]));
                        let b = f32_to_u8(f32::from_le_bytes([
                            srow[so + 8],
                            srow[so + 9],
                            srow[so + 10],
                            srow[so + 11],
                        ]));
                        let a = f32_to_u8(f32::from_le_bytes([
                            srow[so + 12],
                            srow[so + 13],
                            srow[so + 14],
                            srow[so + 15],
                        ]));
                        let doff = x * 4;
                        drow[doff] = b;
                        drow[doff + 1] = g;
                        drow[doff + 2] = r;
                        drow[doff + 3] = a;
                    }
                }
                _ => unreachable!("handled by block branch"),
            }
        }
        return Ok(out);
    }

    // 2. Block-compressed formats (`start_row` is aligned to `bh`)
    debug_assert_eq!(start_row % bh, 0);
    let blocks_x = width.div_ceil(bw);
    let block_rows = row_count.div_ceil(bh);
    let mut block_px = vec![0u32; bw * bh];
    let mut row_buf = vec![0u32; width * bh];

    for by in 0..block_rows {
        let base_y = start_row + by * bh;
        let valid_rows = (total_height - base_y).min(bh).min(row_count - by * bh);
        for bx in 0..blocks_x {
            let blk_idx = by * blocks_x + bx;
            let blk_off = blk_idx * bpb;
            let blk_bytes = &raw_src[blk_off..blk_off + bpb];
            decode_single_block(fmt, blk_bytes, &mut block_px)?;

            let x0 = bx * bw;
            let copy_w = (width - x0).min(bw);
            for ly in 0..valid_rows {
                let src_off = ly * bw;
                let dst_off = ly * width + x0;
                row_buf[dst_off..dst_off + copy_w]
                    .copy_from_slice(&block_px[src_off..src_off + copy_w]);
            }
        }
        for ly in 0..valid_rows {
            let local_y = by * bh + ly;
            let drow = &mut out[local_y * stride..(local_y + 1) * stride];
            write_u32_pixels_to_bmp_row(kind, &row_buf[ly * width..(ly + 1) * width], drow);
        }
    }
    Ok(out)
}

/// Streaming row-band BMP `BlobReader` for linear uncompressed & block-compressed textures.
/// Keeps peak memory bounded to a single hot band (~256 KiB) with `O(1)` random seeks.
struct UnityTextureBmpReader {
    raw_plan: BlobPlan,
    spec: UnityTextureBmpSpec,
    header: Bytes,
    file_size: u64,
    row_stride: usize,
    band_rows: usize,
    hot_band: Mutex<Option<(usize, Bytes)>>,
}

impl UnityTextureBmpReader {
    fn new(raw_plan: BlobPlan, spec: UnityTextureBmpSpec) -> Self {
        let kind = spec.bmp_kind();
        let header = build_bmp_header(spec.width, spec.height, kind);
        let row_stride = kind.row_stride(spec.width);
        let file_size = spec.bmp_file_size();
        let (_, bh, _) = spec.format.linear_layout().unwrap_or((1, 1, 4));
        let bh = bh as usize;
        // Pick a band height aligned to `bh` (~256 KiB decoded bytes, clamped to [bh, height]).
        let raw_rows = (TARGET_BAND_BYTES / row_stride.max(1)).max(bh);
        let band_rows = raw_rows.div_ceil(bh) * bh;
        Self {
            raw_plan,
            spec,
            header,
            file_size,
            row_stride,
            band_rows: band_rows.min((spec.height as usize).div_ceil(bh) * bh),
            hot_band: Mutex::new(None),
        }
    }

    fn decode_band(&self, band_idx: usize, ctx: &IoCtx) -> VfsResult<Bytes> {
        {
            let guard = self.hot_band.lock();
            if let Some((idx, ref data)) = *guard
                && idx == band_idx
            {
                return Ok(data.clone());
            }
        }
        ctx.cancel.check()?;
        let start_row = band_idx * self.band_rows;
        let height = self.spec.height as usize;
        let width = self.spec.width as usize;
        let row_count = (height - start_row).min(self.band_rows);
        let (bw_u, bh_u, bpb) = self
            .spec
            .format
            .linear_layout()
            .ok_or_else(|| VfsError::corrupt_archive("streaming reader requires linear format"))?;
        let (bw, bh) = (bw_u as usize, bh_u as usize);
        let blocks_x = width.div_ceil(bw);
        let start_block_y = start_row / bh;
        let num_block_y = row_count.div_ceil(bh);
        let src_off = (start_block_y * blocks_x * bpb) as u64;
        let src_len = num_block_y * blocks_x * bpb;

        let raw_bytes = read_exact_from_plan(
            &self.raw_plan,
            ctx,
            src_off,
            src_len,
            "Unity Texture2D source",
        )?;
        let decoded = Bytes::from(decode_linear_rows(
            self.spec.format,
            width,
            height,
            start_row,
            row_count,
            &raw_bytes,
        )?);
        *self.hot_band.lock() = Some((band_idx, decoded.clone()));
        Ok(decoded)
    }

    fn read_range_sync(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
        ctx.cancel.check()?;
        if dst.is_empty() || offset >= self.file_size {
            return Ok(0);
        }
        let want = ((self.file_size - offset) as usize).min(dst.len());
        let hdr_len = self.header.len() as u64;
        let mut written = 0usize;

        // 1. Copy overlapping BMP header portion from memory (0 upstream I/O!)
        if offset < hdr_len {
            let h_off = offset as usize;
            let take = ((hdr_len - offset) as usize).min(want);
            dst[..take].copy_from_slice(&self.header[h_off..h_off + take]);
            written += take;
        }

        // 2. Stream remaining pixel bytes band-by-band
        while written < want {
            ctx.cancel.check()?;
            let cur_pix = (offset + written as u64 - hdr_len) as usize;
            let cur_row = cur_pix / self.row_stride;
            let band_idx = cur_row / self.band_rows;
            let band_start_byte = band_idx * self.band_rows * self.row_stride;
            let band_data = self.decode_band(band_idx, ctx)?;
            let in_band = cur_pix - band_start_byte;
            let avail = band_data.len().saturating_sub(in_band);
            let take = avail.min(want - written);
            if take == 0 {
                break;
            }
            dst[written..written + take].copy_from_slice(&band_data[in_band..in_band + take]);
            written += take;
        }
        Ok(written)
    }
}

impl BlobReader for UnityTextureBmpReader {
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        let n = self.read_range_sync(ctx, offset, dst)?;
        Ok(ReadIntoOut::Filled(n))
    }

    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 || offset >= self.file_size {
            return MaybeAsync::ready(Ok(Bytes::new()));
        }
        let want = ((self.file_size - offset) as usize).min(len);
        // Zero-copy slice fast path for header-only peeks
        if offset + want as u64 <= self.header.len() as u64 {
            let s = offset as usize;
            return MaybeAsync::ready(Ok(self.header.slice(s..s + want)));
        }
        let mut buf = vec![0u8; want];
        let res = self.read_range_sync(ctx, offset, &mut buf).map(|n| {
            buf.truncate(n);
            Bytes::from(buf)
        });
        MaybeAsync::ready(res)
    }
}

fn tegra_block_height_from_log2(log2: u8) -> BlockHeight {
    match log2 {
        0 => BlockHeight::One,
        1 => BlockHeight::Two,
        2 => BlockHeight::Four,
        3 => BlockHeight::Eight,
        4 => BlockHeight::Sixteen,
        _ => BlockHeight::ThirtyTwo,
    }
}

/// Full mip-0 decode into a complete BMP buffer (used for Crunch, PVRTC, and Switch Tegra-swizzled
/// textures, then cached in `DecodedEntryCache`).
fn decode_full_bmp_blocking(
    raw_plan: &BlobPlan,
    raw_size: u64,
    spec: &UnityTextureBmpSpec,
    ctx: &IoCtx,
) -> VfsResult<Bytes> {
    ctx.cancel.check()?;
    let width = spec.width as usize;
    let height = spec.height as usize;
    let kind = spec.bmp_kind();
    let header = build_bmp_header(spec.width, spec.height, kind);
    let stride = kind.row_stride(spec.width);
    let mut raw = read_exact_from_plan(
        raw_plan,
        ctx,
        0,
        raw_size as usize,
        "Unity Texture2D source",
    )?;

    // Optional Switch Tegra Block-Linear deswizzle when `m_PlatformBlob` indicates tiled layout.
    if let Some(bh_log2) = spec.tegra_block_height_log2
        && let Some((bw, bh, bpb)) = spec.format.linear_layout()
    {
        let wb = spec.width.div_ceil(bw);
        let hb = spec.height.div_ceil(bh);
        let blk_h = tegra_block_height_from_log2(bh_log2);
        if let Ok(linear) =
            tegra_swizzle::swizzle::deswizzle_block_linear(wb, hb, 1, &raw, blk_h, bpb as u32)
        {
            raw = linear;
        }
    }

    if spec.format.linear_layout().is_some() {
        let pixels = decode_linear_rows(spec.format, width, height, 0, height, &raw)?;
        let mut bmp = Vec::with_capacity(header.len() + pixels.len());
        bmp.extend_from_slice(&header);
        bmp.extend_from_slice(&pixels);
        return Ok(Bytes::from(bmp));
    }

    // Crunch / PVRTC full-image decode -> `Vec<u32>` (`[B, G, R, A]` LE)
    let mut px_u32 = vec![0u32; width * height];
    match spec.format {
        UnityTexFormat::Dxt1Crunched
        | UnityTexFormat::Dxt5Crunched
        | UnityTexFormat::EtcRgb4Crunched
        | UnityTexFormat::Etc2Rgba8Crunched => {
            texture2ddecoder::decode_unity_crunch(&raw, width, height, &mut px_u32)
                .or_else(|_| texture2ddecoder::decode_crunch(&raw, width, height, &mut px_u32))
                .map_err(|e| {
                    VfsError::corrupt_archive(format!("Unity Crunch texture decode failed: {e}"))
                })?;
        }
        UnityTexFormat::PvrtcRgb2 | UnityTexFormat::PvrtcRgba2 => {
            texture2ddecoder::decode_pvrtc_2bpp(&raw, width, height, &mut px_u32)
                .map_err(|e| VfsError::corrupt_archive(format!("PVRTC 2bpp decode failed: {e}")))?;
        }
        UnityTexFormat::PvrtcRgb4 | UnityTexFormat::PvrtcRgba4 => {
            texture2ddecoder::decode_pvrtc_4bpp(&raw, width, height, &mut px_u32)
                .map_err(|e| VfsError::corrupt_archive(format!("PVRTC 4bpp decode failed: {e}")))?;
        }
        _ => unreachable!(),
    }

    let mut bmp = Vec::with_capacity(header.len() + stride * height);
    bmp.extend_from_slice(&header);
    let mut row_bytes = vec![0u8; stride];
    for y in 0..height {
        write_u32_pixels_to_bmp_row(kind, &px_u32[y * width..(y + 1) * width], &mut row_bytes);
        bmp.extend_from_slice(&row_bytes);
    }
    Ok(Bytes::from(bmp))
}

/// Opens a `Texture2D` entry as a virtual `.bmp` `BlobPlan`.
pub(crate) fn open_texture_as_bmp(
    raw_plan: BlobPlan,
    raw_size: u64,
    spec: UnityTextureBmpSpec,
    cache_key: DecodedEntryKey,
    decode_pool: Arc<DecodedEntryCache>,
    memory_limit_bytes: u64,
    ctx: &IoCtx,
) -> MaybeAsync<VfsResult<BlobPlan>> {
    if let Err(e) = ctx.cancel.check() {
        return MaybeAsync::ready(Err(e));
    }

    if spec.supports_streaming_bands() {
        let total = spec.bmp_file_size();
        let reader = Arc::new(UnityTextureBmpReader::new(raw_plan, spec));
        return MaybeAsync::ready(Ok(BlobPlan::from_reader(
            reader,
            LogicalRange::exact(0, total),
        )));
    }

    if let Some(cached) = decode_pool.get(cache_key) {
        return MaybeAsync::ready(Ok(BlobPlan::from_memory(cached)));
    }
    let bmp_size = spec.bmp_file_size();
    if bmp_size > memory_limit_bytes || raw_size > memory_limit_bytes {
        return MaybeAsync::ready(Err(VfsError::new(
            VfsErrorKind::OutOfSpace,
            format!(
                "Unity Texture2D BMP ({bmp_size} B) exceeds decode memory_limit ({memory_limit_bytes} B)"
            ),
        )));
    }

    let ctx_c = ctx.clone();
    MaybeAsync::pending(async move {
        let bytes = blocking::unblock(move || {
            decode_full_bmp_blocking(&raw_plan, raw_size, &spec, &ctx_c)
        })
        .await?;
        decode_pool.insert(cache_key, bytes.clone());
        Ok(BlobPlan::from_memory(bytes))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anymount_core::{BlobExecutor, BlobFingerprint, NodeKey};

    fn test_fp() -> BlobFingerprint {
        BlobFingerprint {
            key: NodeKey::ROOT_SEED,
            size: None,
            modified: None,
            changed: None,
            transform_hash: 0,
        }
    }

    #[test]
    fn bmp_headers_and_streaming_pixel_decode_match_exact_specs() {
        futures_lite::future::block_on(async {
            let ctx = IoCtx::default();
            let pool = Arc::new(DecodedEntryCache::new(4 * 1024 * 1024));

            // 1. 3x2 RGB24 (opaque -> 24-bit BGR BMP, row stride = 12 with 3 bytes padding!)
            // Unity bottom-up row 0 = red, green, blue; row 1 = white, black, yellow
            let rgb24_raw: Vec<u8> = vec![
                255, 0, 0, 0, 255, 0, 0, 0, 255, // row 0 (bottom)
                255, 255, 255, 0, 0, 0, 255, 255, 0, // row 1 (top)
            ];
            let spec24 =
                UnityTextureBmpSpec::try_new(3, 2, 3, rgb24_raw.len() as u64, 19, None).unwrap();
            assert_eq!(spec24.bmp_kind(), BmpKind::Bgr24);
            assert_eq!(spec24.bmp_file_size(), 54 + 12 * 2);

            let plan24 = open_texture_as_bmp(
                BlobPlan::from_memory(Bytes::from(rgb24_raw)),
                18,
                spec24,
                DecodedEntryKey {
                    fingerprint: test_fp(),
                    entry_index: 1,
                },
                Arc::clone(&pool),
                8 * 1024 * 1024,
                &ctx,
            )
            .await
            .unwrap();
            let bmp24 = BlobExecutor::read_owned(&plan24, &ctx, 0, 1024)
                .await
                .unwrap();
            assert_eq!(&bmp24[0..2], b"BM");
            assert_eq!(bmp24.len(), 78);
            assert_eq!(u32::from_le_bytes(bmp24[10..14].try_into().unwrap()), 54);
            assert_eq!(u16::from_le_bytes(bmp24[28..30].try_into().unwrap()), 24);
            // Row 0 BGR + 3 zero padding bytes
            assert_eq!(
                &bmp24[54..66],
                &[0, 0, 255, 0, 255, 0, 255, 0, 0, 0, 0, 0]
            );
            // Row 1 BGR + 3 zero padding bytes
            assert_eq!(
                &bmp24[66..78],
                &[255, 255, 255, 0, 0, 0, 0, 255, 255, 0, 0, 0]
            );

            // 2. 2x2 RGBA32 (alpha -> 32-bit V4 BGRA BMP, 122B header) + mid-file seek!
            let rgba32_raw: Vec<u8> = vec![
                10, 20, 30, 40, 50, 60, 70, 80, // row 0
                90, 100, 110, 120, 130, 140, 150, 255, // row 1
            ];
            let spec32 =
                UnityTextureBmpSpec::try_new(2, 2, 4, rgba32_raw.len() as u64, 19, None).unwrap();
            assert_eq!(spec32.bmp_kind(), BmpKind::Bgra32);
            assert_eq!(spec32.bmp_file_size(), 122 + 8 * 2);

            let plan32 = open_texture_as_bmp(
                BlobPlan::from_memory(Bytes::from(rgba32_raw)),
                16,
                spec32,
                DecodedEntryKey {
                    fingerprint: test_fp(),
                    entry_index: 2,
                },
                Arc::clone(&pool),
                8 * 1024 * 1024,
                &ctx,
            )
            .await
            .unwrap();
            let bmp32 = BlobExecutor::read_owned(&plan32, &ctx, 0, 1024)
                .await
                .unwrap();
            assert_eq!(bmp32.len(), 138);
            assert_eq!(u32::from_le_bytes(bmp32[14..18].try_into().unwrap()), 108); // BITMAPV4HEADER
            assert_eq!(u32::from_le_bytes(bmp32[30..34].try_into().unwrap()), 3); // BI_BITFIELDS
            assert_eq!(&bmp32[122..130], &[30, 20, 10, 40, 70, 60, 50, 80]);
            // Random mid-file seek spanning header -> pixel boundary
            let mid = BlobExecutor::read_owned(&plan32, &ctx, 118, 12)
                .await
                .unwrap();
            assert_eq!(&mid[..], &bmp32[118..130]);

            // 3. 5x2 Alpha8 (single-channel -> 8-bit grayscale palette BMP, 1078B header, stride=8)
            let a8_raw: Vec<u8> = vec![1, 2, 3, 4, 5, 10, 20, 30, 40, 255];
            let spec8 =
                UnityTextureBmpSpec::try_new(5, 2, 1, a8_raw.len() as u64, 19, None).unwrap();
            assert_eq!(spec8.bmp_kind(), BmpKind::Gray8);
            assert_eq!(spec8.bmp_file_size(), 1078 + 8 * 2);

            let plan8 = open_texture_as_bmp(
                BlobPlan::from_memory(Bytes::from(a8_raw)),
                10,
                spec8,
                DecodedEntryKey {
                    fingerprint: test_fp(),
                    entry_index: 3,
                },
                Arc::clone(&pool),
                8 * 1024 * 1024,
                &ctx,
            )
            .await
            .unwrap();
            let bmp8 = BlobExecutor::read_owned(&plan8, &ctx, 0, 2048)
                .await
                .unwrap();
            assert_eq!(bmp8.len(), 1094);
            // Palette entry 200 = [200, 200, 200, 0]
            assert_eq!(&bmp8[54 + 200 * 4..54 + 201 * 4], &[200, 200, 200, 0]);
            assert_eq!(&bmp8[1078..1086], &[1, 2, 3, 4, 5, 0, 0, 0]);
            assert_eq!(&bmp8[1086..1094], &[10, 20, 30, 40, 255, 0, 0, 0]);

            // 4. 4x4 DXT1 (BC1) solid red block: color0 = RGB565(31,0,0) = 0xF800, color1 = 0, indices = 0
            let dxt1_red: Vec<u8> = vec![0x00, 0xF8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
            let spec_dxt1 =
                UnityTextureBmpSpec::try_new(4, 4, 10, dxt1_red.len() as u64, 19, None).unwrap();
            assert_eq!(spec_dxt1.bmp_kind(), BmpKind::Bgr24);
            let plan_dxt1 = open_texture_as_bmp(
                BlobPlan::from_memory(Bytes::from(dxt1_red)),
                8,
                spec_dxt1,
                DecodedEntryKey {
                    fingerprint: test_fp(),
                    entry_index: 4,
                },
                Arc::clone(&pool),
                8 * 1024 * 1024,
                &ctx,
            )
            .await
            .unwrap();
            let bmp_dxt1 = BlobExecutor::read_owned(&plan_dxt1, &ctx, 0, 1024)
                .await
                .unwrap();
            assert_eq!(bmp_dxt1.len(), 54 + 12 * 4);
            // First pixel should be pure red -> BGR = [0, 0, 255]
            assert_eq!(&bmp_dxt1[54..57], &[0, 0, 255]);
        });
    }
}
