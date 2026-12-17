use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::Arc;

use anymount_archive::{
    ArchiveFormat, ArchivePool, DetectMode, FormatOptionMap, UnpackNode, UnpackPolicyPatch,
};
use anymount_core::{BlobExecutor, FsNode, IoCtx, PathMatcherSpec, PathRule, VfsPathRef};
use anymount_op_unity::{UnityAssetsFormat, UnityFsFormat};
use anymount_source_memfs::MemFs;
use rabex::files::bundlefile::{BundleFileBuilder, CompressionType};
use rabex::files::serializedfile::build_common_offset_map;
use rabex::files::serializedfile::builder::SerializedFileBuilder;
use rabex::objects::{ClassId, ClassIdType};
use rabex::typetree::typetree_cache::TypeTreeCache;
use serde::Serialize;

fn p(s: &str) -> VfsPathRef<'_> {
    VfsPathRef::from_canonical(s).expect("valid canonical path")
}

#[derive(Serialize)]
#[allow(non_snake_case)]
struct UnityTextAsset {
    m_Name: String,
    m_Script: String,
}

impl ClassIdType for UnityTextAsset {
    const CLASS_ID: ClassId = ClassId::TextAsset;
}

#[derive(Serialize)]
#[allow(non_snake_case)]
struct UnityStreamedResource {
    m_Source: String,
    m_Offset: u64,
    m_Size: u64,
}

#[derive(Serialize)]
#[allow(non_snake_case)]
struct UnityAudioClip {
    m_Name: String,
    m_LoadType: i32,
    m_Channels: i32,
    m_Frequency: i32,
    m_BitsPerSample: i32,
    m_Length: f32,
    m_IsTrackerFormat: bool,
    m_Ambisonic: bool,
    m_SubsoundIndex: i32,
    m_PreloadAudioData: bool,
    m_LoadInBackground: bool,
    m_Legacy3D: bool,
    m_Resource: UnityStreamedResource,
    m_CompressionFormat: i32,
}

impl ClassIdType for UnityAudioClip {
    const CLASS_ID: ClassId = ClassId::AudioClip;
}

fn build_synthetic_serialized_file(embed_typetree: bool, resource_name: &str, res_off: u64, res_len: u64) -> Vec<u8> {
    let unity_version = "2020.3.30f1".parse().unwrap();
    let tpk = TypeTreeCache::embedded();
    let common_offset_map = build_common_offset_map(&tpk.inner, &unity_version);
    let mut sf =
        SerializedFileBuilder::new(&unity_version, &tpk, &common_offset_map, embed_typetree);

    sf.add_object(&UnityTextAsset {
        m_Name: "dialogue_ja".to_string(),
        // >256 bytes with multi-byte CJK spanning across the 256-byte peek boundary!
        m_Script: format!(
            "Hello from Unity TextAsset!\nLine 2: 东方咒术泡泡\n{}",
            "博丽灵梦雾雨魔理沙".repeat(12)
        ),
    })
    .expect("add text asset");

    sf.add_object(&UnityAudioClip {
        m_Name: "se_click".to_string(),
        m_LoadType: 0,
        m_Channels: 2,
        m_Frequency: 44_100,
        m_BitsPerSample: 16,
        m_Length: 1.25,
        m_IsTrackerFormat: false,
        m_Ambisonic: false,
        m_SubsoundIndex: 0,
        m_PreloadAudioData: true,
        m_LoadInBackground: false,
        m_Legacy3D: false,
        m_Resource: UnityStreamedResource {
            m_Source: format!("archive:/CAB-demo/{resource_name}"),
            m_Offset: res_off,
            m_Size: res_len,
        },
        m_CompressionFormat: 1,
    })
    .expect("add audio clip");

    let mut out = Cursor::new(Vec::new());
    sf.write(&mut out).expect("write serialized file");
    out.into_inner()
}

/// Builds a genuine UnityFS v6 (Unity 2018.4.2f1) LZ4 bundle with NO 16-byte header alignment,
/// exercising the exact format where upstream `rabex 0.3.3` fails with an off-by-1 `read_bool()`.
fn build_unityfs_v6_lz4(entry_name: &str, payload: &[u8]) -> Vec<u8> {
    let comp_data = lz4_flex::block::compress(payload);

    let mut blocks_info = Vec::new();
    blocks_info.extend_from_slice(&[0u8; 16]); // uncompressed data hash
    blocks_info.extend_from_slice(&1i32.to_be_bytes()); // 1 block
    blocks_info.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    blocks_info.extend_from_slice(&(comp_data.len() as u32).to_be_bytes());
    blocks_info.extend_from_slice(&2u16.to_be_bytes()); // LZ4
    blocks_info.extend_from_slice(&1i32.to_be_bytes()); // 1 dir entry
    blocks_info.extend_from_slice(&0i64.to_be_bytes()); // offset
    blocks_info.extend_from_slice(&(payload.len() as i64).to_be_bytes()); // size
    blocks_info.extend_from_slice(&4u32.to_be_bytes()); // serialized flag
    blocks_info.extend_from_slice(entry_name.as_bytes());
    blocks_info.push(0);

    let comp_info = lz4_flex::block::compress(&blocks_info);

    let mut out = Vec::new();
    out.extend_from_slice(b"UnityFS\0");
    out.extend_from_slice(&6u32.to_be_bytes()); // format version 6
    out.extend_from_slice(b"5.x.x\0");
    out.extend_from_slice(b"2018.4.2f1\0");
    let size_pos = out.len();
    out.extend_from_slice(&0i64.to_be_bytes()); // placeholder total size
    out.extend_from_slice(&(comp_info.len() as u32).to_be_bytes());
    out.extend_from_slice(&(blocks_info.len() as u32).to_be_bytes());
    out.extend_from_slice(&(0x40u32 | 2u32).to_be_bytes()); // combined + LZ4 blocks_info
    out.extend_from_slice(&comp_info);
    out.extend_from_slice(&comp_data);
    let total = out.len() as i64;
    out[size_pos..size_pos + 8].copy_from_slice(&total.to_be_bytes());
    out
}

fn build_unityfs_bundle(compression: CompressionType, files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = BundleFileBuilder::unityfs(7, &"2020.3.30f1".parse().unwrap());
    for &(name, data) in files {
        builder
            .add_file(name, Cursor::new(data))
            .expect("add file to UnityFS");
    }
    let mut out = Cursor::new(Vec::new());
    builder
        .write(&mut out, compression)
        .expect("write UnityFS bundle");
    out.into_inner()
}

#[test]
fn unityfs_unpacks_none_lz4_and_lzma_with_random_seeks_and_extensionless_magic() {
    futures_lite::future::block_on(async {
        // Multi-block payload (> 256 KiB) to exercise multi-block LZ4 random seeks across block boundaries!
        let big_payload: Vec<u8> = (0..(300 * 1024))
            .map(|i| ((i * 31 + (i >> 8) * 17) & 0xFF) as u8)
            .collect();
        let small_payload = b"hello-unityfs-small-entry";

        let none_bundle = build_unityfs_bundle(
            CompressionType::None,
            &[("CAB-none", &big_payload), ("meta.txt", small_payload)],
        );
        let lz4_bundle = build_unityfs_bundle(
            CompressionType::Lz4,
            &[("CAB-lz4", &big_payload), ("meta.txt", small_payload)],
        );
        let lzma_bundle = build_unityfs_bundle(
            CompressionType::Lzma,
            &[("CAB-lzma", &big_payload), ("meta.txt", small_payload)],
        );

        let v6_bundle = build_unityfs_v6_lz4("CAB-v6-2018", small_payload);

        let mem = Arc::new(MemFs::new(0x101));
        mem.state().insert_file(p("raw.unity3d"), none_bundle).unwrap();
        // Extensionless UnityFS bundle (like Switch StreamingAssets!)
        mem.state().insert_file(p("scenearea"), lz4_bundle).unwrap();
        mem.state().insert_file(p("solid.bundle"), lzma_bundle).unwrap();
        mem.state()
            .insert_file(p("legacy2018"), v6_bundle)
            .unwrap();

        let formats: Vec<Arc<dyn ArchiveFormat>> = vec![Arc::new(UnityFsFormat)];
        let node = UnpackNode::new(
            mem as Arc<dyn FsNode>,
            formats,
            ArchivePool::new(8 * 1024 * 1024, 16 * 1024 * 1024),
            0x102,
        )
        .with_detect_mode(DetectMode::Magic);

        let ctx = IoCtx::default();

        // 1. Extensionless `scenearea` detected as directory via `UnityFS\0` magic!
        let root_items = node.list(&ctx, p(""), None).await.unwrap();
        let scene_meta = root_items
            .iter()
            .find(|m| m.canonical_name.as_ref() == "scenearea")
            .unwrap();
        assert!(scene_meta.is_dir(), "extensionless UnityFS bundle must appear as dir in magic mode");

        // 2. Verify full read + random mid-file seeks across LZ4 block boundaries (None, LZ4, LZMA)
        for (vpath, expected) in [
            ("raw.unity3d/CAB-none", &big_payload[..]),
            ("scenearea/CAB-lz4", &big_payload[..]),
            ("solid.bundle/CAB-lzma", &big_payload[..]),
            ("scenearea/meta.txt", &small_payload[..]),
            ("legacy2018/CAB-v6-2018", &small_payload[..]),
        ] {
            let (meta, plan) = node.open_read(&ctx, p(vpath)).await.unwrap();
            assert_eq!(meta.blob_size(), Some(expected.len() as u64));
            let full = BlobExecutor::read_owned(&plan, &ctx, 0, expected.len())
                .await
                .unwrap();
            assert!(full[..] == *expected, "full read mismatch for {vpath}");

            if expected.len() > 200_000 {
                for &(off, len) in &[(131_000usize, 500usize), (262_000, 10_000), (0, 64)] {
                    let sl = BlobExecutor::read_owned(&plan, &ctx, off as u64, len)
                        .await
                        .unwrap();
                    assert!(
                        sl[..] == expected[off..off + len],
                        "random seek mismatch for {vpath} at {off}+{len}"
                    );
                }
            }
        }
    });
}

#[test]
fn unity_nested_unityfs_and_stripped_serialized_file_with_companion_ress() {
    futures_lite::future::block_on(async {
        let resource_blob = b"PREFIX__FSB5_FAKE_AUDIO_STREAM_PAYLOAD_12345__SUFFIX".to_vec();
        let audio_off = 8u64;
        let audio_len = 36u64;

        // Build a STRIPPED TypeTree SerializedFile (embed_typetree = false!) to verify embedded TPK!
        let cab_bytes =
            build_synthetic_serialized_file(false, "CAB-demo.resource", audio_off, audio_len);

        // Pack CAB-demo + companion CAB-demo.resource inside an LZ4 UnityFS bundle!
        let bundle = build_unityfs_bundle(
            CompressionType::Lz4,
            &[("CAB-demo", &cab_bytes), ("CAB-demo.resource", &resource_blob)],
        );

        let mem = Arc::new(MemFs::new(0x201));
        mem.state().insert_file(p("pack.bundle"), bundle).unwrap();
        // Also mount a standalone `.assets` + companion `.resource` at top level!
        mem.state()
            .insert_file(p("standalone.assets"), cab_bytes.clone())
            .unwrap();
        mem.state()
            .insert_file(p("CAB-demo.resource"), resource_blob.clone())
            .unwrap();

        let formats: Vec<Arc<dyn ArchiveFormat>> =
            vec![Arc::new(UnityFsFormat), Arc::new(UnityAssetsFormat)];
        let node = UnpackNode::new(
            mem as Arc<dyn FsNode>,
            formats,
            ArchivePool::new(8 * 1024 * 1024, 16 * 1024 * 1024),
            0x202,
        )
        .with_detect_mode(DetectMode::Magic);

        let ctx = IoCtx::default();

        // Check BOTH nested (`pack.bundle/CAB-demo/...`) AND standalone (`standalone.assets/...`)!
        for prefix in ["pack.bundle/CAB-demo", "standalone.assets"] {
            // 1. `_manifest.json` exists and reports stripped TypeTree + 2 objects
            let (_, man_plan) = node
                .open_read(&ctx, p(&format!("{prefix}/_manifest.json")))
                .await
                .unwrap();
            let man_bytes = BlobExecutor::read_owned(&man_plan, &ctx, 0, 64 * 1024)
                .await
                .unwrap();
            let man_json: serde_json::Value = serde_json::from_slice(&man_bytes).unwrap();
            assert_eq!(man_json["object_count"], 2);
            assert_eq!(man_json["has_embedded_typetree"], false);
            assert_eq!(man_json["companion_siblings"]["CAB-demo.resource"], true);

            // 2. TextAsset is exposed directly as zero-copy UTF-8 `.txt`!
            let (_, txt_plan) = node
                .open_read(&ctx, p(&format!("{prefix}/TextAsset/dialogue_ja.txt")))
                .await
                .unwrap();
            let txt = BlobExecutor::read_owned(&txt_plan, &ctx, 0, 4096)
                .await
                .unwrap();
            assert_eq!(
                std::str::from_utf8(&txt).unwrap(),
                format!(
                    "Hello from Unity TextAsset!\nLine 2: 东方咒术泡泡\n{}",
                    "博丽灵梦雾雨魔理沙".repeat(12)
                )
            );

            // 3. AudioClip metadata `.meta.json` + lazy zero-copy companion `.fsb` slice!
            let (_, meta_plan) = node
                .open_read(&ctx, p(&format!("{prefix}/AudioClip/se_click.meta.json")))
                .await
                .unwrap();
            let meta_bytes = BlobExecutor::read_owned(&meta_plan, &ctx, 0, 16 * 1024)
                .await
                .unwrap();
            let meta_json: serde_json::Value = serde_json::from_slice(&meta_bytes).unwrap();
            assert_eq!(meta_json["fields"]["m_Frequency"], 44_100);
            assert_eq!(meta_json["fields"]["m_Channels"], 2);

            let (_, aud_plan) = node
                .open_read(&ctx, p(&format!("{prefix}/AudioClip/se_click.fsb")))
                .await
                .unwrap();
            let aud = BlobExecutor::read_owned(&aud_plan, &ctx, 0, 4096)
                .await
                .unwrap();
            assert_eq!(
                &aud[..],
                &resource_blob[audio_off as usize..(audio_off + audio_len) as usize]
            );
        }
    });
}

#[derive(Serialize)]
#[allow(non_snake_case)]
struct UnityGlTextureSettings {
    m_FilterMode: i32,
    m_Aniso: i32,
    m_MipBias: f32,
    m_WrapU: i32,
    m_WrapV: i32,
    m_WrapW: i32,
}

#[derive(Serialize)]
#[allow(non_snake_case)]
struct UnityStreamingInfo {
    offset: u64,
    size: u32,
    path: String,
}

#[derive(Serialize)]
#[allow(non_snake_case)]
struct UnityTexture2D {
    m_Name: String,
    m_ForcedFallbackFormat: i32,
    m_DownscaleFallback: bool,
    m_IsAlphaChannelOptional: bool,
    m_Width: i32,
    m_Height: i32,
    m_CompleteImageSize: u32,
    m_MipsStripped: i32,
    m_TextureFormat: i32,
    m_MipCount: i32,
    m_IsReadable: bool,
    m_IsPreProcessed: bool,
    m_IgnoreMasterTextureLimit: bool,
    m_StreamingMipmaps: bool,
    m_StreamingMipmapsPriority: i32,
    m_ImageCount: i32,
    m_TextureDimension: i32,
    m_TextureSettings: UnityGlTextureSettings,
    m_LightmapFormat: i32,
    m_ColorSpace: i32,
    m_PlatformBlob: Vec<u8>,
    #[serde(rename = "image data")]
    image_data: Vec<u8>,
    m_StreamData: UnityStreamingInfo,
}

impl ClassIdType for UnityTexture2D {
    const CLASS_ID: ClassId = ClassId::Texture2D;
}

#[test]
fn unity_assets_texture_bmp_and_raw_format_options() {
    // 1. Validate format_options enforcement
    let fmt = UnityAssetsFormat;
    assert!(fmt.validate_format_options(&BTreeMap::from([("texture".into(), "bmp".into())])).is_ok());
    assert!(fmt.validate_format_options(&BTreeMap::from([("texture".into(), "raw".into())])).is_ok());
    assert!(fmt.validate_format_options(&BTreeMap::from([("texture".into(), "jpg".into())])).is_err());
    assert!(fmt.validate_format_options(&BTreeMap::from([("unknown".into(), "1".into())])).is_err());

    futures_lite::future::block_on(async {
        // 2x2 RGBA32 raw pixels (bottom-up)
        let rgba: Vec<u8> = vec![
            10, 20, 30, 255, 40, 50, 60, 128,
            70, 80, 90, 64, 100, 110, 120, 255,
        ];
        let unity_version = "2020.3.30f1".parse().unwrap();
        let tpk = TypeTreeCache::embedded();
        let common_offset_map = build_common_offset_map(&tpk.inner, &unity_version);
        let mut sf =
            SerializedFileBuilder::new(&unity_version, &tpk, &common_offset_map, false);
        sf.add_object(&UnityTexture2D {
            m_Name: "icon_demo".to_string(),
            m_ForcedFallbackFormat: 4,
            m_DownscaleFallback: false,
            m_IsAlphaChannelOptional: false,
            m_Width: 2,
            m_Height: 2,
            m_CompleteImageSize: rgba.len() as u32,
            m_MipsStripped: 0,
            m_TextureFormat: 4, // RGBA32
            m_MipCount: 1,
            m_IsReadable: true,
            m_IsPreProcessed: false,
            m_IgnoreMasterTextureLimit: false,
            m_StreamingMipmaps: false,
            m_StreamingMipmapsPriority: 0,
            m_ImageCount: 1,
            m_TextureDimension: 2,
            m_TextureSettings: UnityGlTextureSettings {
                m_FilterMode: 1,
                m_Aniso: 1,
                m_MipBias: 0.0,
                m_WrapU: 1,
                m_WrapV: 1,
                m_WrapW: 1,
            },
            m_LightmapFormat: 0,
            m_ColorSpace: 1,
            m_PlatformBlob: Vec::new(),
            image_data: rgba.clone(),
            m_StreamData: UnityStreamingInfo {
                offset: 0,
                size: 0,
                path: String::new(),
            },
        })
        .expect("add Texture2D");
        let mut out = Cursor::new(Vec::new());
        sf.write(&mut out).expect("write serialized file");

        let mem = Arc::new(MemFs::new(0x301));
        mem.state().insert_file(p("tex.assets"), out.into_inner()).unwrap();

        // Share ONE ArchivePool between bmp and raw nodes to confirm options_tag isolates TOCs!
        let shared_pool = ArchivePool::new(8 * 1024 * 1024, 16 * 1024 * 1024);
        let formats: Vec<Arc<dyn ArchiveFormat>> = vec![Arc::new(UnityAssetsFormat)];

        let bmp_node = UnpackNode::new(
            Arc::clone(&mem) as Arc<dyn FsNode>,
            formats.clone(),
            Arc::clone(&shared_pool),
            0x302,
        );

        let mut raw_opts = FormatOptionMap::new();
        raw_opts.insert("unity_assets", "texture", "raw");
        let raw_node = UnpackNode::new(
            mem as Arc<dyn FsNode>,
            formats,
            shared_pool,
            0x303,
        )
        .with_format_options(raw_opts);

        let ctx = IoCtx::default();

        // Default node exposes `.bmp` (122B V4 header + 16B BGRA)
        let (_, bmp_plan) = bmp_node
            .open_read(&ctx, p("tex.assets/Texture2D/icon_demo.bmp"))
            .await
            .unwrap();
        let bmp = BlobExecutor::read_owned(&bmp_plan, &ctx, 0, 1024)
            .await
            .unwrap();
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(bmp.len(), 122 + 16);
        assert_eq!(&bmp[122..130], &[30, 20, 10, 255, 60, 50, 40, 128]);

        // Raw-mode node exposes `.raw` with exact untouched RGBA bytes
        let (_, raw_plan) = raw_node
            .open_read(&ctx, p("tex.assets/Texture2D/icon_demo.raw"))
            .await
            .unwrap();
        let raw = BlobExecutor::read_owned(&raw_plan, &ctx, 0, 1024)
            .await
            .unwrap();
        assert_eq!(&raw[..], &rgba[..]);
        assert!(raw_node.lookup(&ctx, p("tex.assets/Texture2D/icon_demo.bmp")).await.is_err());
    });
}

#[test]
fn unity_inner_path_rule_overrides_global_recursive_setting() {
    futures_lite::future::block_on(async {
        let resource_blob = b"PREFIX__FSB5_FAKE_AUDIO_STREAM_PAYLOAD_12345__SUFFIX".to_vec();
        let cab_bytes = build_synthetic_serialized_file(false, "CAB-demo.resource", 8, 36);
        let bundle = build_unityfs_bundle(
            CompressionType::Lz4,
            &[("CAB-demo", &cab_bytes), ("CAB-demo.resource", &resource_blob)],
        );

        let mem = Arc::new(MemFs::new(0x401));
        mem.state().insert_file(p("sub/pack.bundle"), bundle).unwrap();

        let formats: Vec<Arc<dyn ArchiveFormat>> =
            vec![Arc::new(UnityFsFormat), Arc::new(UnityAssetsFormat)];
        let ctx = IoCtx::default();

        // 1. Global recursive=false, single inner rule `**/*.bundle/**` with detect=magic + recursive=true
        let node_enable = UnpackNode::new(
            Arc::clone(&mem) as Arc<dyn FsNode>,
            formats.clone(),
            ArchivePool::new(8 * 1024 * 1024, 16 * 1024 * 1024),
            0x402,
        )
        .with_recursive(false)
        .with_rules(vec![PathRule {
            matcher: PathMatcherSpec::from_globs(["**/*.bundle/**"]),
            patch: UnpackPolicyPatch {
                detect_mode: Some(DetectMode::Magic),
                recursive: Some(true),
                ..Default::default()
            },
        }])
        .unwrap();

        let cab_meta = node_enable
            .lookup(&ctx, p("sub/pack.bundle/CAB-demo"))
            .await
            .unwrap();
        assert!(cab_meta.is_dir(), "inner rule recursive=true must expand nested CAB-*");
        let (_, txt_plan) = node_enable
            .open_read(&ctx, p("sub/pack.bundle/CAB-demo/TextAsset/dialogue_ja.txt"))
            .await
            .unwrap();
        let txt = BlobExecutor::read_owned(&txt_plan, &ctx, 0, 4096).await.unwrap();
        assert!(std::str::from_utf8(&txt).unwrap().contains("东方咒术泡泡"));

        // 2. Global recursive=true, single inner rule `**/*.bundle/**` with recursive=false blocks nesting
        let node_block = UnpackNode::new(
            mem as Arc<dyn FsNode>,
            formats,
            ArchivePool::new(8 * 1024 * 1024, 16 * 1024 * 1024),
            0x403,
        )
        .with_recursive(true)
        .with_rules(vec![PathRule {
            matcher: PathMatcherSpec::from_globs(["**/*.bundle/**"]),
            patch: UnpackPolicyPatch {
                detect_mode: Some(DetectMode::Magic),
                recursive: Some(false),
                ..Default::default()
            },
        }])
        .unwrap();

        let cab_file = node_block
            .lookup(&ctx, p("sub/pack.bundle/CAB-demo"))
            .await
            .unwrap();
        assert!(cab_file.is_blob(), "inner rule recursive=false must keep nested CAB-* as file");
    });
}

#[test]
fn unityfs_unpacks_nested_cab_via_flags_format_hint_without_magic_or_data_reads() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use anymount_core::{BlobPlan, BlobReader, Bytes, Capabilities, LogicalRange, MaybeAsync, NodeMeta, ReadIntoOut, VfsResult};

    struct MaxOffsetTracker {
        inner: BlobPlan,
        max_read_end: Arc<AtomicU64>,
    }

    impl BlobReader for MaxOffsetTracker {
        fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
            let res = anymount_core::BlobExecutor::read_into(&self.inner, ctx, offset, dst)?;
            if let ReadIntoOut::Filled(n) = res {
                self.max_read_end
                    .fetch_max(offset.saturating_add(n as u64), Ordering::Relaxed);
            }
            Ok(res)
        }

        fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
            let tracker = Arc::clone(&self.max_read_end);
            let plan = self.inner.clone();
            let ctx = ctx.clone();
            MaybeAsync::pending(async move {
                let b = anymount_core::BlobExecutor::read_owned(&plan, &ctx, offset, len).await?;
                tracker.fetch_max(offset.saturating_add(b.len() as u64), Ordering::Relaxed);
                Ok(b)
            })
        }
    }

    struct TrackingFs {
        inner: Arc<dyn FsNode>,
        max_read_end: Arc<AtomicU64>,
    }

    impl FsNode for TrackingFs {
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
            self.inner.list(ctx, path, limit)
        }

        fn open_read(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
        ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
            let tracker = Arc::clone(&self.max_read_end);
            self.inner.open_read(ctx, path).map(move |res| {
                res.map(|(meta, plan)| {
                    let sz = meta.blob_size().unwrap_or(0);
                    let wrapped = BlobPlan::from_reader(
                        Arc::new(MaxOffsetTracker {
                            inner: plan,
                            max_read_end: tracker,
                        }),
                        LogicalRange::exact(0, sz),
                    );
                    (meta, wrapped)
                })
            })
        }

        fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            self.inner.volume_space_hint(ctx)
        }
    }

    futures_lite::future::block_on(async {
        // Pseudo-random incompressible 256 KiB `.resS` payload so the LZ4 bundle exceeds the
        // 64 KiB `BlobPlanReadSeek` read-ahead window and proves `list()` never touches `.resS` blocks.
        let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut resource_blob = vec![0u8; 256 * 1024];
        for b in &mut resource_blob {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *b = (rng >> 33) as u8;
        }
        let payload = b"FSB5_STREAM_PAYLOAD_ZERO_MAGIC_TEST!";
        resource_blob[8..8 + payload.len()].copy_from_slice(payload);

        let cab_bytes =
            build_synthetic_serialized_file(false, "CAB-demo.resS", 8, payload.len() as u64);

        // Realistic UnityFS directory flags: CAB-demo has FLAG_SERIALIZEDFILE (0x4),
        // CAB-demo.resS has flags = 0x0, and bogus_flagged.resource intentionally has flags = 0x4
        // to verify raw companion suffixes are never misprojected as SerializedFile directories.
        let mut builder = BundleFileBuilder::unityfs(7, &"2020.3.30f1".parse().unwrap());
        builder
            .add_file_with_flags("CAB-demo", Cursor::new(&cab_bytes), 0x4)
            .unwrap();
        builder
            .add_file_with_flags("CAB-demo.resS", Cursor::new(&resource_blob), 0x0)
            .unwrap();
        builder
            .add_file_with_flags("bogus_flagged.resource", Cursor::new(b"RAW"), 0x4)
            .unwrap();
        let mut out = Cursor::new(Vec::new());
        builder.write(&mut out, CompressionType::Lz4).unwrap();
        let bundle = out.into_inner();
        let bundle_len = bundle.len() as u64;

        let mem = Arc::new(MemFs::new(0x501));
        mem.state().insert_file(p("pack.bundle"), bundle).unwrap();

        let max_read_end = Arc::new(AtomicU64::new(0));
        let tracked = Arc::new(TrackingFs {
            inner: Arc::clone(&mem) as Arc<dyn FsNode>,
            max_read_end: Arc::clone(&max_read_end),
        });

        // Default DetectMode::Suffix (NO detect = "magic" anywhere!)
        let formats: Vec<Arc<dyn ArchiveFormat>> =
            vec![Arc::new(UnityFsFormat), Arc::new(UnityAssetsFormat)];
        let node = UnpackNode::new(
            tracked as Arc<dyn FsNode>,
            formats,
            ArchivePool::new(8 * 1024 * 1024, 16 * 1024 * 1024),
            0x502,
        );

        let ctx = IoCtx::default();

        // 1. Listing `pack.bundle` projects CAB-demo as dir via flags & 0x4 WITHOUT reading
        //    compressed storage blocks for CAB-demo or the 256 KiB `.resS` companion!
        let entries = node.list(&ctx, p("pack.bundle"), None).await.unwrap();
        let cab_entry = entries
            .iter()
            .find(|m| m.canonical_name.as_ref() == "CAB-demo")
            .unwrap();
        let ress_entry = entries
            .iter()
            .find(|m| m.canonical_name.as_ref() == "CAB-demo.resS")
            .unwrap();
        let bogus_entry = entries
            .iter()
            .find(|m| m.canonical_name.as_ref() == "bogus_flagged.resource")
            .unwrap();
        assert!(cab_entry.is_dir(), "CAB-demo (flags=0x4) must project as dir in suffix mode");
        assert!(ress_entry.is_blob(), "CAB-demo.resS (flags=0x0) must remain a blob");
        assert!(
            bogus_entry.is_blob(),
            ".resource must remain a blob even if flags=0x4"
        );

        let read_after_list = max_read_end.load(Ordering::Relaxed);
        assert!(
            read_after_list < bundle_len / 4,
            "listing pack.bundle must read only header+blocks_info, not decompress data blocks (read up to {read_after_list} of {bundle_len} bytes)"
        );

        // 2. Reading assets inside CAB-demo (including sibling slice from `.resS`) works cleanly!
        let (_, audio_plan) = node
            .open_read(&ctx, p("pack.bundle/CAB-demo/AudioClip/se_click.fsb"))
            .await
            .unwrap();
        let audio = BlobExecutor::read_owned(&audio_plan, &ctx, 0, payload.len())
            .await
            .unwrap();
        assert_eq!(&audio[..], payload);

        // 3. When `unity_assets` format is NOT enabled, `CAB-demo` stays a regular file blob!
        let fs_only = UnpackNode::new(
            mem as Arc<dyn FsNode>,
            vec![Arc::new(UnityFsFormat) as Arc<dyn ArchiveFormat>],
            ArchivePool::new(8 * 1024 * 1024, 16 * 1024 * 1024),
            0x503,
        );
        let cab_blob = fs_only
            .lookup(&ctx, p("pack.bundle/CAB-demo"))
            .await
            .unwrap();
        assert!(
            cab_blob.is_blob(),
            "CAB-demo must stay a blob when unity_assets format is disabled"
        );
    });
}
