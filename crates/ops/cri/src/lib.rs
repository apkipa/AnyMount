#![forbid(unsafe_code)]

//! CRIWARE native archive format drivers for AnyMount `unpack`.
//!
//! Currently provides `cri_usm` ([`CriUsmFormat`]): a zero-copy multi-extent Sofdec2 `.usm`
//! (`CRID`) demuxer exposing `@SFV` video (`video.ivf`/`.h264`/`.m2v` with `video.width`,
//! `video.height`, `video.fps`, `video.codec` in [`anymount_core::NodeMeta::attrs`]),
//! `@SFA` audio (`audio_N.adx`/`.hca`), and `@ALP` alpha tracks with optional 64-bit USM
//! stream-key decryption.

mod usm;
mod utf_table;

use anymount_archive::ArchiveRegistry;

pub use usm::CriUsmFormat;

/// Registers native CRIWARE archive format drivers (`cri_usm`) into `registry`.
pub fn register_formats(registry: &mut ArchiveRegistry) {
    registry.register(CriUsmFormat);
}
