use std::io::Cursor;
use std::sync::Arc;

use anymount_archive::{ArchivePool, ArchiveRegistry, UnpackNode};
use anymount_core::{BlobExecutor, FsNode, IoCtx, SinkExecModel, VfsErrorKind, VfsPathRef};
use anymount_graph::{GraphRegistry, LogicalGraph, StatefulRegistry};
use anymount_op_7z::SevenzFormat;
use anymount_ops::XorNode;
use anymount_source_memfs::MemFs;
use sevenz_rust2::encoder_options::AesEncoderOptions;
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod, Password};

fn build_7z(
    entries: &[(&str, &[u8])],
    solid: bool,
    methods: Vec<EncoderConfiguration>,
    encrypt_header: bool,
) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    let mut writer = ArchiveWriter::new(&mut cursor).expect("create 7z writer");
    writer.set_content_methods(methods);
    writer.set_encrypt_header(encrypt_header);
    if solid {
        let sz_entries: Vec<ArchiveEntry> = entries
            .iter()
            .map(|(name, _)| ArchiveEntry::new_file(name))
            .collect();
        let sources: Vec<_> = entries
            .iter()
            .map(|(_, data)| sevenz_rust2::SourceReader::new(Cursor::new(data.to_vec())))
            .collect();
        writer
            .push_archive_entries(sz_entries, sources)
            .expect("push solid 7z entries");
    } else {
        for (name, data) in entries {
            writer
                .push_archive_entry(ArchiveEntry::new_file(name), Some(Cursor::new(*data)))
                .expect("push non-solid 7z entry");
        }
    }
    writer.finish().expect("finish 7z archive");
    cursor.into_inner()
}

fn p(s: &str) -> VfsPathRef<'_> {
    VfsPathRef::from_canonical(s).expect("valid canonical path")
}

async fn read_all(node: &dyn FsNode, ctx: &IoCtx, path: &str) -> Vec<u8> {
    let (meta, plan) = node.open_read(ctx, p(path)).await.expect("open_read");
    let size = meta.blob_size().expect("expected blob") as usize;
    let data = BlobExecutor::read_owned(&plan, ctx, 0, size)
        .await
        .expect("read_owned");
    assert_eq!(data.len(), size);
    data.to_vec()
}

#[test]
fn solid_lzma2_7z_unpack_caches_siblings_and_supports_random_slices() {
    futures_lite::future::block_on(async {
        let payload_a = b"alpha payload ".repeat(200);
        let payload_b = b"beta payload 1234567890 ".repeat(300);
        let payload_c = b"gamma final entry inside solid lzma2 block!".to_vec();
        let archive = build_7z(
            &[
                ("docs/a.txt", &payload_a),
                ("docs/sub/b.bin", &payload_b),
                ("c.txt", &payload_c),
            ],
            true,
            vec![EncoderConfiguration::new(EncoderMethod::LZMA2)],
            false,
        );

        let mem = Arc::new(MemFs::new(0x10));
        mem.state().insert_file(p("pack.7z"), archive).unwrap();
        let pool = ArchivePool::with_default_budgets();
        let reg = ArchiveRegistry::new().with_format(SevenzFormat::new());
        let unpack = UnpackNode::from_registry(mem, &reg, Arc::clone(&pool), 0x7777);
        let ctx = IoCtx::default();

        // Lazy root list projects pack.7z as Tree without decoding entries.
        let root_entries = unpack.list(&ctx, VfsPathRef::ROOT, None).await.unwrap();
        assert_eq!(root_entries.len(), 1);
        assert_eq!(root_entries[0].canonical_name.as_ref(), "pack.7z");
        assert!(root_entries[0].is_dir());
        assert_eq!(pool.decoded_entry_count(), 0);

        // Listing inside archive reveals implicit intermediate directories.
        let inner_root = unpack.list(&ctx, p("pack.7z"), None).await.unwrap();
        let names: Vec<_> = inner_root.iter().map(|m| m.canonical_name.as_ref()).collect();
        assert_eq!(names, vec!["c.txt", "docs"]);

        // Reading a.txt -> b.bin -> c.txt sequentially reuses ONE live solid-block stream
        // without speculatively decompressing unrequested future files ahead of time!
        assert_eq!(read_all(&unpack, &ctx, "pack.7z/docs/a.txt").await, payload_a);
        assert_eq!(pool.stream_open_count(), 1);
        assert_eq!(pool.decoded_entry_count(), 1);
        assert_eq!(read_all(&unpack, &ctx, "pack.7z/docs/sub/b.bin").await, payload_b);
        assert_eq!(pool.stream_open_count(), 1);
        assert_eq!(read_all(&unpack, &ctx, "pack.7z/c.txt").await, payload_c);
        assert_eq!(pool.stream_open_count(), 1);
        assert_eq!(pool.decoded_entry_count(), 3);

        // Partial mid-file slice & backward read hit DecodedEntryCache with 0 extra stream opens.
        let (_, plan) = unpack.open_read(&ctx, p("pack.7z/c.txt")).await.unwrap();
        let mid = BlobExecutor::read_owned(&plan, &ctx, 6, 5).await.unwrap();
        assert_eq!(&mid[..], b"final");
        assert_eq!(read_all(&unpack, &ctx, "pack.7z/docs/a.txt").await, payload_a);
        assert_eq!(pool.stream_open_count(), 1);

        // Jumping directly to c.txt on a fresh pool captures skipped predecessors in 1 pass.
        let pool2 = ArchivePool::with_default_budgets();
        let mem2 = Arc::new(MemFs::new(0x11));
        mem2.state().insert_file(p("pack.7z"), build_7z(
            &[
                ("docs/a.txt", &payload_a),
                ("docs/sub/b.bin", &payload_b),
                ("c.txt", &payload_c),
            ],
            true,
            vec![EncoderConfiguration::new(EncoderMethod::LZMA2)],
            false,
        )).unwrap();
        let unpack2 = UnpackNode::from_registry(mem2, &reg, Arc::clone(&pool2), 0x7778);
        assert_eq!(read_all(&unpack2, &ctx, "pack.7z/c.txt").await, payload_c);
        assert_eq!(pool2.stream_open_count(), 1);
        assert_eq!(pool2.decoded_entry_count(), 3);
        assert_eq!(read_all(&unpack2, &ctx, "pack.7z/docs/a.txt").await, payload_a);
        assert_eq!(pool2.stream_open_count(), 1);
    });
}

#[test]
fn copy_7z_uses_zero_copy_subrange_and_works_over_xor() {
    futures_lite::future::block_on(async {
        let payload = b"zero-copy stored 7z payload behind xor!".to_vec();
        let raw_7z = build_7z(
            &[("raw.txt", &payload)],
            false,
            vec![EncoderConfiguration::new(EncoderMethod::COPY)],
            false,
        );
        let xor_key = 0x5Au8;
        let obf_7z: Vec<u8> = raw_7z.iter().map(|b| b ^ xor_key).collect();

        let mem = Arc::new(MemFs::new(0x20));
        mem.state().insert_file(p("obf.7z"), obf_7z).unwrap();
        let xored = Arc::new(
            XorNode::try_new(mem, Arc::from([xor_key]), 0x1111, None, false).unwrap(),
        );
        let pool = ArchivePool::with_default_budgets();
        let reg = ArchiveRegistry::new().with_format(SevenzFormat::new());
        let unpack = UnpackNode::from_registry(xored, &reg, Arc::clone(&pool), 0x2222);
        let ctx = IoCtx::default();

        let got = read_all(&unpack, &ctx, "obf.7z/raw.txt").await;
        assert_eq!(got, payload);
        // Zero-copy subrange should NEVER touch the decoded entry cache!
        assert_eq!(pool.decoded_entry_count(), 0);
    });
}

#[test]
fn encrypted_aes256_7z_rejects_wrong_password_and_decrypts_with_right_password() {
    futures_lite::future::block_on(async {
        let secret = b"top secret aes256 7z data!".to_vec();
        let pw = Password::from("hunter2");
        let archive = build_7z(
            &[("secret.txt", &secret)],
            false,
            vec![
                AesEncoderOptions::new(pw).into(),
                EncoderConfiguration::new(EncoderMethod::LZMA2),
            ],
            true,
        );

        let mem = Arc::new(MemFs::new(0x30));
        mem.state().insert_file(p("locked.7z"), archive).unwrap();
        let ctx = IoCtx::default();

        let reg = ArchiveRegistry::new().with_format(SevenzFormat::new());
        let bad_unpack = UnpackNode::from_registry(
            Arc::clone(&mem) as Arc<dyn FsNode>,
            &reg,
            ArchivePool::with_default_budgets(),
            0x3333,
        )
        .with_password(Some("wrong"));
        let err = bad_unpack
            .list(&ctx, p("locked.7z"), None)
            .await
            .expect_err("wrong password must fail");
        assert!(matches!(
            err.kind(),
            VfsErrorKind::PermissionDenied | VfsErrorKind::CorruptArchive
        ));

        let good_unpack = UnpackNode::from_registry(
            mem,
            &reg,
            ArchivePool::with_default_budgets(),
            0x4444,
        )
        .with_password(Some("hunter2"));
        assert_eq!(
            read_all(&good_unpack, &ctx, "locked.7z/secret.txt").await,
            secret
        );
    });
}

#[test]
fn zip_slip_path_in_7z_is_rejected() {
    futures_lite::future::block_on(async {
        let evil = build_7z(
            &[("../escape.txt", b"boom")],
            false,
            vec![EncoderConfiguration::new(EncoderMethod::COPY)],
            false,
        );
        let mem = Arc::new(MemFs::new(0x40));
        mem.state().insert_file(p("evil.7z"), evil).unwrap();
        let reg = ArchiveRegistry::new().with_format(SevenzFormat::new());
        let unpack = UnpackNode::from_registry(
            mem,
            &reg,
            ArchivePool::with_default_budgets(),
            0x5555,
        );
        let err = unpack
            .list(&IoCtx::default(), p("evil.7z"), None)
            .await
            .expect_err("Zip Slip must be rejected");
        assert_eq!(err.kind(), VfsErrorKind::CorruptArchive);
    });
}

#[test]
fn toml_graph_compiles_fused_unpack_with_7z_driver() {
    let mut reg = GraphRegistry::new();
    anymount_source_memfs::register(&mut reg);
    let mut archives = ArchiveRegistry::new();
    anymount_op_7z::register_format(&mut archives);
    anymount_archive::register(&mut reg, archives);

    let graph = LogicalGraph::from_toml_str(
        r#"
        [nodes.mem]
        type = "memfs"

        [nodes.sz]
        type = "unpack"
        input = "mem"
        formats = ["7z"]
        toc_budget = "16MiB"
        decode_budget = "32MiB"
        "#,
        &reg,
    )
    .expect("parse & validate TOML");
    let state = StatefulRegistry::new();
    let node = graph
        .compile_node("sz", SinkExecModel::AsyncEventLoop, &reg, &state)
        .expect("compile unpack node");
    assert_eq!(
        node.capabilities().mutability,
        anymount_core::Mutability::ReadOnly
    );
}

#[test]
fn large_7z_streaming_reuses_live_cursor_across_sequential_skip_and_backward_seek() {
    futures_lite::future::block_on(async {
        // Multi-file solid LZMA2 block with `decode_budget = 0`: proves ONE single live stream
        // traverses prefix -> 192 KiB multi-chunk file -> tail file with `stream_open_count == 1`.
        let prefix = b"prefix entry before big file".to_vec();
        let payload: Vec<u8> = (0..192 * 1024).map(|i| ((i * 131 + 17) & 0xFF) as u8).collect();
        let tail = b"tail entry right after big file!".to_vec();
        let raw_7z = build_7z(
            &[
                ("skip.txt", &prefix),
                ("stream.bin", &payload),
                ("tail.txt", &tail),
            ],
            true,
            vec![EncoderConfiguration::new(EncoderMethod::LZMA2)],
            false,
        );

        let mem = Arc::new(MemFs::new(0x90));
        mem.state().insert_file(p("big.7z"), raw_7z).unwrap();
        let pool = ArchivePool::new(4 * 1024 * 1024, 0);
        let reg = ArchiveRegistry::new().with_format(SevenzFormat::new());
        let unpack = UnpackNode::from_registry(mem, &reg, Arc::clone(&pool), 0x91);
        let ctx = IoCtx::default();

        // 1. Traverse prefix -> 6x32 KiB chunks of stream.bin -> tail in ONE single stream open!
        assert_eq!(read_all(&unpack, &ctx, "big.7z/skip.txt").await, prefix);
        assert_eq!(pool.stream_open_count(), 1);

        let (meta, plan) = unpack.open_read(&ctx, p("big.7z/stream.bin")).await.unwrap();
        assert_eq!(meta.blob_size(), Some(payload.len() as u64));

        let mut reconstructed = Vec::new();
        let mut off = 0u64;
        while (off as usize) < payload.len() {
            let chunk = BlobExecutor::read_owned(&plan, &ctx, off, 32 * 1024)
                .await
                .unwrap();
            assert!(!chunk.is_empty());
            reconstructed.extend_from_slice(&chunk);
            off += chunk.len() as u64;
        }
        assert_eq!(reconstructed, payload);
        assert_eq!(pool.stream_open_count(), 1);

        assert_eq!(read_all(&unpack, &ctx, "big.7z/tail.txt").await, tail);
        assert_eq!(pool.stream_open_count(), 1);
        assert_eq!(pool.decoded_entry_count(), 0);

        // 2. Rewind + forward skip + backward seek on the same solid block.
        let mid = BlobExecutor::read_owned(&plan, &ctx, 40_000, 1024).await.unwrap();
        assert_eq!(mid, &payload[40_000..41_024]);
        assert_eq!(pool.stream_open_count(), 2);
        let jumped = BlobExecutor::read_owned(&plan, &ctx, 120_000, 2048).await.unwrap();
        assert_eq!(jumped, &payload[120_000..122_048]);
        assert_eq!(pool.stream_open_count(), 2);
        let rewound = BlobExecutor::read_owned(&plan, &ctx, 123, 512).await.unwrap();
        assert_eq!(rewound, &payload[123..635]);
        assert_eq!(pool.stream_open_count(), 3);
    });
}
