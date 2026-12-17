#![forbid(unsafe_code)]

//! Zero-copy virtual Matroska (`.mkv`) remux operator (`mux_mkv`) for AnyMount.
//!
//! Combines unpacked elementary video (`.ivf` VP9/VP8/AV1 or `.h264` Annex-B) and 16-bit PCM
//! `.wav` audio tracks into seekable Matroska `.mkv` virtual files with exact `SeekHead` and
//! `Cues` tables without buffering video/audio payloads in RAM. Supports configurable output
//! layouts (`collapse`, `keep_tracks`, `inside`).

mod mkv_builder;
mod node;

#[cfg(feature = "graph")]
mod graph_binding;

#[cfg(feature = "graph")]
pub use graph_binding::register;
pub use node::{
    MkvDetectMode, MkvIndexPool, MkvLayout, MuxMkvNode, MuxMkvOptions, MuxMkvPolicy,
    MuxMkvPolicyPatch,
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use anymount_archive::{ArchiveFormat, ArchivePool, UnpackNode};
    use anymount_core::{BlobExecutor, FsNode, IoCtx, VfsErrorKind, VfsPathRef};
    use anymount_op_cri::CriUsmFormat;
    use anymount_source_memfs::MemFs;

    use super::*;

    fn p(s: &str) -> VfsPathRef<'_> {
        VfsPathRef::from_canonical(s).unwrap()
    }

    fn build_synthetic_ivf(width: u16, height: u16, frames: &[(&[u8], u64)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"DKIF");
        out.extend_from_slice(&0u16.to_le_bytes()); // version
        out.extend_from_slice(&32u16.to_le_bytes()); // header len
        out.extend_from_slice(b"VP90");
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&30u32.to_le_bytes()); // timebase den (30 fps)
        out.extend_from_slice(&1u32.to_le_bytes()); // timebase num
        out.extend_from_slice(&(frames.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        for &(payload, pts) in frames {
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&pts.to_le_bytes());
            out.extend_from_slice(payload);
        }
        out
    }

    fn build_synthetic_wav(sample_rate: u32, channels: u16, sample_frames: usize) -> Vec<u8> {
        let data_len = (sample_frames * usize::from(channels) * 2) as u32;
        let riff_len = 36 + data_len;
        let block_align = channels * 2;
        let byte_rate = sample_rate * u32::from(block_align);
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_len.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..sample_frames {
            let s = ((i % 256) as i16).wrapping_mul(64);
            for _ in 0..channels {
                out.extend_from_slice(&s.to_le_bytes());
            }
        }
        out
    }

    fn push_usm_chunk(out: &mut Vec<u8>, magic: &[u8; 4], chno: u8, data_type: u8, payload: &[u8]) {
        let pad = (4 - (payload.len() % 4)) % 4;
        let chunk_size = (24 + payload.len() + pad) as u32;
        out.extend_from_slice(magic);
        out.extend_from_slice(&chunk_size.to_be_bytes());
        out.push(0);
        out.push(0x18);
        out.extend_from_slice(&(pad as u16).to_be_bytes());
        out.push(chno);
        out.extend_from_slice(&[0, 0]);
        out.push(data_type);
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&3000u32.to_be_bytes());
        out.extend_from_slice(&[0u8; 8]);
        out.extend_from_slice(payload);
        out.resize(out.len() + pad, 0);
    }

    #[test]
    fn mux_mkv_supports_all_three_layouts_and_produces_valid_seekable_matroska() {
        futures_lite::future::block_on(async {
            // VP9 keyframe header byte: frame_marker=10, profile=00, show_existing=0, frame_type=0 => 0x80
            // VP9 interframe header byte: frame_marker=10, profile=00, show_existing=0, frame_type=1 => 0x84
            let mut key_f = vec![0x80u8; 256];
            key_f[1] = 0x42;
            let mut inter_f = vec![0x84u8; 180];
            inter_f[1] = 0x99;

            // 45 frames @ 30 fps = 1.5s, keyframes at frame 0 and frame 30 -> 2 Clusters + 2 CuePoints!
            let mut ivf_frames: Vec<(&[u8], u64)> = Vec::new();
            for i in 0..45u64 {
                if i % 30 == 0 {
                    ivf_frames.push((&key_f, i));
                } else {
                    ivf_frames.push((&inter_f, i));
                }
            }
            let ivf = build_synthetic_ivf(1280, 720, &ivf_frames);
            let wav = build_synthetic_wav(48_000, 2, 48_000); // 1.0s stereo 16-bit PCM

            let mem = Arc::new(MemFs::new(0xE001));
            mem.state()
                .insert_file(p("Movie/ending.usm/video.ivf"), ivf)
                .unwrap();
            mem.state()
                .insert_file(p("Movie/ending.usm/audio_0.wav"), wav.clone())
                .unwrap();
            mem.state()
                .insert_file(p("Movie/readme.txt"), b"hello".to_vec())
                .unwrap();

            let ctx = IoCtx::default();

            // 1. Layout = Collapse (default): `Movie/ending.usm/` collapses into `Movie/ending.mkv`
            let collapse = MuxMkvNode::new(
                Arc::clone(&mem) as Arc<dyn FsNode>,
                MuxMkvOptions {
                    layout: MkvLayout::Collapse,
                    ..MuxMkvOptions::default()
                },
                MkvIndexPool::new(16),
                0xE010,
            );
            let list_c = collapse.list(&ctx, p("Movie"), None).await.unwrap();
            let mut names_c: Vec<String> =
                list_c.iter().map(|m| m.canonical_name.to_string()).collect();
            names_c.sort();
            assert_eq!(names_c, vec!["ending.mkv", "readme.txt"]);
            assert_eq!(
                collapse
                    .lookup(&ctx, p("Movie/ending.usm"))
                    .await
                    .unwrap_err()
                    .kind(),
                VfsErrorKind::NotFound
            );

            let (mkv_meta, mkv_plan) = collapse.open_read(&ctx, p("Movie/ending.mkv")).await.unwrap();
            let mkv_size = mkv_meta.blob_size().unwrap() as usize;
            let mkv = BlobExecutor::read_owned(&mkv_plan, &ctx, 0, mkv_size)
                .await
                .unwrap();
            assert_eq!(mkv.len(), mkv_size);
            // Verify EBML magic, docType "matroska", Segment, SeekHead, V_VP9, A_MS/ACM (PCM WFX), Cluster, Cues
            assert_eq!(&mkv[0..4], &[0x1A, 0x45, 0xDF, 0xA3]);
            assert!(mkv.windows(8).any(|w| w == b"matroska"));
            assert!(mkv.windows(5).any(|w| w == b"V_VP9"));
            assert!(mkv.windows(8).any(|w| w == b"A_MS/ACM"));
            assert!(mkv.windows(4).any(|w| w == [0x1C, 0x53, 0xBB, 0x6B]), "must contain Cues");

            // Random mid-file seeks spanning arena headers & upstream video/WAV payloads match full stream!
            for &(off, len) in &[(0usize, 128usize), (77, 513), (mkv_size / 2, 4096), (mkv_size - 96, 96)] {
                let slice = BlobExecutor::read_owned(&mkv_plan, &ctx, off as u64, len)
                    .await
                    .unwrap();
                assert_eq!(&slice[..], &mkv[off..off + len], "random seek mismatch at {off}");
            }

            // 2. Layout = KeepTracks: BOTH `ending.mkv` AND `ending.usm/` appear side-by-side!
            let keep = MuxMkvNode::new(
                Arc::clone(&mem) as Arc<dyn FsNode>,
                MuxMkvOptions {
                    layout: MkvLayout::KeepTracks,
                    ..MuxMkvOptions::default()
                },
                MkvIndexPool::new(16),
                0xE020,
            );
            let list_k = keep.list(&ctx, p("Movie"), None).await.unwrap();
            let mut names_k: Vec<String> =
                list_k.iter().map(|m| m.canonical_name.to_string()).collect();
            names_k.sort();
            assert_eq!(names_k, vec!["ending.mkv", "ending.usm", "readme.txt"]);
            assert!(keep.lookup(&ctx, p("Movie/ending.usm/video.ivf")).await.is_ok());

            // 3. Layout = Inside: `ending.usm/` stays a folder with `ending.mkv` inside it!
            let inside = MuxMkvNode::new(
                mem as Arc<dyn FsNode>,
                MuxMkvOptions {
                    layout: MkvLayout::Inside,
                    ..MuxMkvOptions::default()
                },
                MkvIndexPool::new(16),
                0xE030,
            );
            let list_i = inside.list(&ctx, p("Movie/ending.usm"), None).await.unwrap();
            let mut names_i: Vec<String> =
                list_i.iter().map(|m| m.canonical_name.to_string()).collect();
            names_i.sort();
            assert_eq!(names_i, vec!["audio_0.wav", "ending.mkv", "video.ivf"]);
            let (in_meta, in_plan) = inside
                .open_read(&ctx, p("Movie/ending.usm/ending.mkv"))
                .await
                .unwrap();
            assert_eq!(in_meta.blob_size(), Some(mkv_size as u64));
            let in_bytes = BlobExecutor::read_owned(&in_plan, &ctx, 0, mkv_size)
                .await
                .unwrap();
            assert_eq!(&in_bytes[..], &mkv[..]);
        });
    }

    #[test]
    fn pipeline_cri_usm_to_mux_mkv_remuxes_usm_directly() {
        futures_lite::future::block_on(async {
            let kf = vec![0x80u8; 128];
            let ivf = build_synthetic_ivf(640, 360, &[(&kf, 0), (&kf, 1), (&kf, 2)]);
            let mut usm = Vec::new();
            push_usm_chunk(&mut usm, b"CRID", 0, 1, b"HDR");
            push_usm_chunk(&mut usm, b"@SFV", 0, 0, &ivf[..60]);
            push_usm_chunk(&mut usm, b"@SFV", 0, 0, &ivf[60..]);

            let mem = Arc::new(MemFs::new(0xE101));
            mem.state().insert_file(p("intro.usm"), usm).unwrap();

            let unpack: Arc<dyn FsNode> = Arc::new(UnpackNode::new(
                mem,
                vec![Arc::new(CriUsmFormat) as Arc<dyn ArchiveFormat>],
                ArchivePool::new(8 * 1024 * 1024, 8 * 1024 * 1024),
                0xE102,
            ));
            let mkv_node = MuxMkvNode::new(
                unpack,
                MuxMkvOptions::default(),
                MkvIndexPool::new(16),
                0xE103,
            );

            let ctx = IoCtx::default();
            let root_entries = mkv_node.list(&ctx, VfsPathRef::ROOT, None).await.unwrap();
            assert_eq!(root_entries.len(), 1);
            assert_eq!(root_entries[0].canonical_name.as_ref(), "intro.mkv");

            let (meta, plan) = mkv_node.open_read(&ctx, p("intro.mkv")).await.unwrap();
            let data = BlobExecutor::read_owned(&plan, &ctx, 0, meta.blob_size().unwrap() as usize)
                .await
                .unwrap();
            assert_eq!(&data[0..4], &[0x1A, 0x45, 0xDF, 0xA3]);
            assert!(data.windows(5).any(|w| w == b"V_VP9"));
        });
    }

    #[test]
    fn mux_mkv_remuxes_h264_annexb_with_avcc_codec_private() {
        futures_lite::future::block_on(async {
            // Minimal Annex-B stream: SPS (type 7), PPS (type 8), IDR slice (type 5), non-IDR slice (type 1)
            let mut h264 = Vec::new();
            h264.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9]);
            h264.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0xB0]);
            h264.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x01, 0x02, 0x03]);
            h264.extend_from_slice(&[0, 0, 1, 0x41, 0x9A, 0x22, 0x33]);

            let mem = Arc::new(MemFs::new(0xE201));
            mem.state()
                .insert_file(p("clip/video.h264"), h264)
                .unwrap();

            let node = MuxMkvNode::new(
                mem,
                MuxMkvOptions {
                    detect: MkvDetectMode::Content,
                    ..MuxMkvOptions::default()
                },
                MkvIndexPool::new(16),
                0xE202,
            );
            let ctx = IoCtx::default();
            let (meta, plan) = node.open_read(&ctx, p("clip.mkv")).await.unwrap();
            let data = BlobExecutor::read_owned(&plan, &ctx, 0, meta.blob_size().unwrap() as usize)
                .await
                .unwrap();
            assert_eq!(&data[0..4], &[0x1A, 0x45, 0xDF, 0xA3]);
            assert!(data.windows(15).any(|w| w == b"V_MPEG4/ISO/AVC"));
            // CodecPrivate element ID 0x63A2 followed by avcC version=1, profile=0x64, compat=0x00, level=0x28
            assert!(
                data.windows(6)
                    .any(|w| w == [0x63, 0xA2, 0x80 | 21, 0x01, 0x64, 0x00])
            );
        });
    }

    #[test]
    fn mux_mkv_suffix_mode_and_path_rules_skip_unmatched_dirs_without_ancestor_walks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use anymount_core::{Capabilities, MaybeAsync, NodeMeta, VfsResult};

        struct CountingFs {
            inner: Arc<dyn FsNode>,
            list_calls: Arc<AtomicUsize>,
        }

        impl FsNode for CountingFs {
            fn capabilities(&self) -> Capabilities {
                self.inner.capabilities()
            }
            fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
                self.inner.lookup(ctx, path)
            }
            fn list(
                &self,
                ctx: &IoCtx,
                path: VfsPathRef<'_>,
                limit: Option<usize>,
            ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
                self.list_calls.fetch_add(1, Ordering::Relaxed);
                self.inner.list(ctx, path, limit)
            }
            fn open_read(
                &self,
                ctx: &IoCtx,
                path: VfsPathRef<'_>,
            ) -> MaybeAsync<VfsResult<(NodeMeta, anymount_core::BlobPlan)>> {
                self.inner.open_read(ctx, path)
            }
            fn volume_space_hint(
                &self,
                ctx: &IoCtx,
            ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
                self.inner.volume_space_hint(ctx)
            }
        }

        futures_lite::future::block_on(async {
            use anymount_core::{PathMatcherSpec, PathRule};

            let mem = Arc::new(MemFs::new(0xE301));
            // 50 `.bundle` dirs + 1 `.usm` track bundle + 1 plain dir + 1 `.zip` containing video tracks
            for i in 0..50 {
                let path_s = format!("aa/StandaloneWindows64/asset_{i:03}.bundle/CAB-001");
                mem.state()
                    .insert_file(p(&path_s), b"dummy".to_vec())
                    .unwrap();
            }
            let kf = vec![0x80u8; 128];
            let ivf = build_synthetic_ivf(640, 360, &[(&kf, 0)]);
            mem.state()
                .insert_file(p("Movie/opening.usm/video.ivf"), ivf.clone())
                .unwrap();
            mem.state()
                .insert_file(p("clips/raw_clip/video.ivf"), ivf.clone())
                .unwrap();
            mem.state()
                .insert_file(p("packs/demo.zip/video.ivf"), ivf.clone())
                .unwrap();

            let list_calls = Arc::new(AtomicUsize::new(0));
            let counting: Arc<dyn FsNode> = Arc::new(CountingFs {
                inner: Arc::clone(&mem) as Arc<dyn FsNode>,
                list_calls: Arc::clone(&list_calls),
            });
            // Base policy: default `detect = Suffix`, `suffixes = [".usm"]`.
            // Rules opt in plain `clips/*` and `packs/*.zip` with `detect = Content` (zero hardcoded format blacklist!).
            let node = MuxMkvNode::new(
                counting,
                MuxMkvOptions::default(),
                MkvIndexPool::new(16),
                0xE302,
            )
            .with_rules(vec![
                PathRule {
                    matcher: PathMatcherSpec::from_parts(vec!["clips/*".into()], vec![], None),
                    patch: MuxMkvPolicyPatch {
                        detect: Some(MkvDetectMode::Content),
                        ..Default::default()
                    },
                },
                PathRule {
                    matcher: PathMatcherSpec::from_parts(vec!["packs/*.zip".into()], vec![], None),
                    patch: MuxMkvPolicyPatch {
                        detect: Some(MkvDetectMode::Content),
                        suffixes: Some(Arc::from([Arc::<str>::from(".zip")])),
                        ..Default::default()
                    },
                },
            ])
            .unwrap();
            let ctx = IoCtx::default();

            // 1. Listing `aa/StandaloneWindows64` (50 `.bundle` dirs) must do ONLY 1 upstream.list()!
            list_calls.store(0, Ordering::Relaxed);
            let entries = node.list(&ctx, p("aa/StandaloneWindows64"), None).await.unwrap();
            assert_eq!(entries.len(), 50);
            assert_eq!(
                list_calls.load(Ordering::Relaxed),
                1,
                "suffix mode must never descend into non-matching directories"
            );

            // 2. Looking up a `.bundle` dir or a missing `desktop.ini` inside it must do ZERO upstream.list()!
            list_calls.store(0, Ordering::Relaxed);
            let bmeta = node
                .lookup(&ctx, p("aa/StandaloneWindows64/asset_000.bundle"))
                .await
                .unwrap();
            assert!(bmeta.is_dir());
            assert_eq!(
                node.lookup(&ctx, p("aa/StandaloneWindows64/asset_000.bundle/desktop.ini"))
                    .await
                    .unwrap_err()
                    .kind(),
                VfsErrorKind::NotFound
            );
            assert_eq!(
                list_calls.load(Ordering::Relaxed),
                0,
                "lookup of non-matching dir and missing desktop.ini must do ZERO upstream.list() calls"
            );

            // 3. Collapsed bundle members (`Movie/opening.usm/video.ivf`) and the collapsed dir
            //    itself return NotFound, while normal directories preserve IsADirectory on open_read!
            assert_eq!(
                node.lookup(&ctx, p("Movie/opening.usm/video.ivf"))
                    .await
                    .unwrap_err()
                    .kind(),
                VfsErrorKind::NotFound
            );
            assert_eq!(
                node.open_read(&ctx, p("Movie/opening.usm/video.ivf"))
                    .await
                    .unwrap_err()
                    .kind(),
                VfsErrorKind::NotFound
            );
            assert_eq!(
                node.open_read(&ctx, p("Movie/opening.usm"))
                    .await
                    .unwrap_err()
                    .kind(),
                VfsErrorKind::NotFound
            );
            assert_eq!(
                node.open_read(&ctx, p("aa/StandaloneWindows64/asset_000.bundle"))
                    .await
                    .unwrap_err()
                    .kind(),
                VfsErrorKind::IsADirectory
            );
            assert!(node.lookup(&ctx, p("Movie/opening.mkv")).await.is_ok());

            // 4. Rules enable content detection on plain folders AND `.zip` archives with zero format hardcoding!
            let clip_list = node.list(&ctx, p("clips"), None).await.unwrap();
            assert_eq!(clip_list.len(), 1);
            assert_eq!(clip_list[0].canonical_name.as_ref(), "raw_clip.mkv");
            assert!(node.open_read(&ctx, p("clips/raw_clip.mkv")).await.is_ok());

            let pack_list = node.list(&ctx, p("packs"), None).await.unwrap();
            assert_eq!(pack_list.len(), 1);
            assert_eq!(pack_list[0].canonical_name.as_ref(), "demo.mkv");
            assert!(node.open_read(&ctx, p("packs/demo.mkv")).await.is_ok());

            // 5. volume_space_hint propagates upstream total_bytes and zeroes free/available bytes.
            let mem_space = mem.volume_space_hint(&ctx).await.expect("memfs volume space");
            let mkv_space = node
                .volume_space_hint(&ctx)
                .await
                .expect("mux_mkv must forward upstream volume_space_hint");
            assert_eq!(mkv_space.total_bytes, mem_space.total_bytes);
            assert_eq!(mkv_space.free_bytes, 0);
            assert_eq!(mkv_space.available_bytes, 0);

            // 6. Mixed-case suffix dir (`Upper.USM`) on CaseSensitive upstream with `!match_case`
            //    must resolve identically on `list()`, `lookup()`, and `open_read()`!
            mem.state()
                .insert_file(p("Movie/Upper.USM/video.ivf"), ivf)
                .unwrap();
            let movie_entries = node.list(&ctx, p("Movie"), None).await.unwrap();
            assert!(
                movie_entries.iter().any(|m| m.canonical_name.as_ref() == "Upper.mkv"),
                "list() must project Upper.USM as Upper.mkv"
            );
            assert!(node.lookup(&ctx, p("Movie/Upper.mkv")).await.is_ok());
            assert!(node.open_read(&ctx, p("Movie/Upper.mkv")).await.is_ok());
        });
    }
}
