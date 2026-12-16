use std::io::Cursor;
use std::sync::Arc;

use anymount_archive::{ArchiveFormat, ArchivePool, DetectMode, UnpackNode};
use anymount_core::{BlobExecutor, FsNode, IoCtx, VfsPathRef};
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

            // 3. AudioClip metadata `.meta.json` + lazy zero-copy companion `.resource` slice!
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
                .open_read(&ctx, p(&format!("{prefix}/AudioClip/se_click.resource")))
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
