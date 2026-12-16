use std::sync::Arc;

use anymount_archive::{ArchivePool, ArchiveRegistry, UnpackNode};
use anymount_core::{BlobExecutor, FsNode, IoCtx, SinkExecModel, VfsErrorKind, VfsPathRef};
use path_charset::CharsetPolicy;
use anymount_graph::{GraphRegistry, LogicalGraph, StatefulRegistry};
use anymount_op_rar::RarFormat;
use anymount_ops::XorNode;
use anymount_source_memfs::MemFs;
use rars::{ArchiveVersion, Builder};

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
fn rar5_stored_uses_zero_copy_subrange_and_works_over_xor() {
    futures_lite::future::block_on(async {
        let payload = b"zero-copy stored RAR5 payload behind XOR!".to_vec();
        let mut b = Builder::new(ArchiveVersion::Rar50).store(true);
        b.add_bytes(b"nested/data.txt".to_vec(), payload.clone(), None, None)
            .unwrap();
        let raw_rar = b.to_bytes().unwrap();

        let xor_key = 0x3Cu8;
        let obf_rar: Vec<u8> = raw_rar.iter().map(|x| x ^ xor_key).collect();

        let mem = Arc::new(MemFs::new(0x10));
        mem.state().insert_file(p("obf.rar"), obf_rar).unwrap();
        let xored = Arc::new(
            XorNode::try_new(mem, Arc::from([xor_key]), 0x1111, None, false).unwrap(),
        );
        let pool = ArchivePool::with_default_budgets();
        let reg = ArchiveRegistry::new().with_format(RarFormat::new());
        let unpack = UnpackNode::from_registry(xored, &reg, Arc::clone(&pool), 0x2222);
        let ctx = IoCtx::default();

        assert_eq!(read_all(&unpack, &ctx, "obf.rar/nested/data.txt").await, payload);
        // Zero-copy stored subrange must NEVER populate the decoded entry cache!
        assert_eq!(pool.decoded_entry_count(), 0);
    });
}

#[test]
fn rar5_solid_compressed_caches_batch_and_supports_random_slices() {
    futures_lite::future::block_on(async {
        let payload_a = b"alpha solid rar5 payload ".repeat(200);
        let payload_b = b"beta solid rar5 payload 9876543210 ".repeat(250);
        let payload_c = b"gamma final entry inside solid RAR5!".to_vec();

        let mut b = Builder::new(ArchiveVersion::Rar50)
            .store(false)
            .solid(true);
        b.add_bytes(b"docs/a.txt".to_vec(), payload_a.clone(), None, None)
            .unwrap();
        b.add_bytes(b"docs/sub/b.bin".to_vec(), payload_b.clone(), None, None)
            .unwrap();
        b.add_bytes(b"c.txt".to_vec(), payload_c.clone(), None, None)
            .unwrap();
        let archive = b.to_bytes().unwrap();

        let mem = Arc::new(MemFs::new(0x20));
        mem.state().insert_file(p("solid.rar"), archive).unwrap();
        let pool = ArchivePool::with_default_budgets();
        let reg = ArchiveRegistry::new().with_format(RarFormat::new());
        let unpack = UnpackNode::from_registry(mem, &reg, Arc::clone(&pool), 0x3333);
        let ctx = IoCtx::default();

        // Lazy root list projects solid.rar as Tree without decoding.
        let root_entries = unpack.list(&ctx, VfsPathRef::ROOT, None).await.unwrap();
        assert_eq!(root_entries.len(), 1);
        assert!(root_entries[0].is_dir());
        assert_eq!(pool.decoded_entry_count(), 0);

        let inner_root = unpack.list(&ctx, p("solid.rar"), None).await.unwrap();
        let names: Vec<_> = inner_root.iter().map(|m| m.canonical_name.as_ref()).collect();
        assert_eq!(names, vec!["c.txt", "docs"]);

        // Reading a.txt -> b.bin -> c.txt sequentially reuses ONE live solid stream
        // without speculatively decompressing unrequested future files ahead of time!
        assert_eq!(read_all(&unpack, &ctx, "solid.rar/docs/a.txt").await, payload_a);
        assert_eq!(pool.stream_open_count(), 1);
        assert_eq!(pool.decoded_entry_count(), 1);
        assert_eq!(read_all(&unpack, &ctx, "solid.rar/docs/sub/b.bin").await, payload_b);
        assert_eq!(pool.stream_open_count(), 1);
        assert_eq!(read_all(&unpack, &ctx, "solid.rar/c.txt").await, payload_c);
        assert_eq!(pool.stream_open_count(), 1);
        assert_eq!(pool.decoded_entry_count(), 3);

        // Random mid-file slice & backward read hit DecodedEntryCache with 0 extra stream opens.
        let (_, plan) = unpack.open_read(&ctx, p("solid.rar/c.txt")).await.unwrap();
        let mid = BlobExecutor::read_owned(&plan, &ctx, 6, 5).await.unwrap();
        assert_eq!(&mid[..], b"final");
        assert_eq!(read_all(&unpack, &ctx, "solid.rar/docs/a.txt").await, payload_a);
        assert_eq!(pool.stream_open_count(), 1);

        // Jumping directly to c.txt on a fresh pool captures skipped predecessors in 1 pass.
        let pool2 = ArchivePool::with_default_budgets();
        let mut b2 = Builder::new(ArchiveVersion::Rar50).store(false).solid(true);
        b2.add_bytes(b"docs/a.txt".to_vec(), payload_a.clone(), None, None).unwrap();
        b2.add_bytes(b"docs/sub/b.bin".to_vec(), payload_b.clone(), None, None).unwrap();
        b2.add_bytes(b"c.txt".to_vec(), payload_c.clone(), None, None).unwrap();
        let mem2 = Arc::new(MemFs::new(0x21));
        mem2.state().insert_file(p("solid.rar"), b2.to_bytes().unwrap()).unwrap();
        let unpack2 = UnpackNode::from_registry(mem2, &reg, Arc::clone(&pool2), 0x3334);
        assert_eq!(read_all(&unpack2, &ctx, "solid.rar/c.txt").await, payload_c);
        assert_eq!(pool2.stream_open_count(), 1);
        assert_eq!(pool2.decoded_entry_count(), 3);
        assert_eq!(read_all(&unpack2, &ctx, "solid.rar/docs/a.txt").await, payload_a);
        assert_eq!(pool2.stream_open_count(), 1);
    });
}

#[test]
fn rar5_aes_encrypted_header_and_data() {
    futures_lite::future::block_on(async {
        let secret = b"top secret AES-256 RAR5 content!".repeat(20);
        let mut b = Builder::new(ArchiveVersion::Rar50)
            .password(Some(b"secret-pass".to_vec()))
            .header_encryption(true);
        b.add_bytes(b"vault/secret.txt".to_vec(), secret.clone(), None, None)
            .unwrap();
        let archive = b.to_bytes().unwrap();

        let mem = Arc::new(MemFs::new(0x30));
        mem.state().insert_file(p("vault.rar"), archive).unwrap();
        let ctx = IoCtx::default();

        let reg = ArchiveRegistry::new().with_format(RarFormat::new());
        // Wrong password fails with PermissionDenied.
        let bad = UnpackNode::from_registry(
            Arc::clone(&mem) as Arc<dyn FsNode>,
            &reg,
            ArchivePool::with_default_budgets(),
            0x4444,
        )
        .with_password(Some("nope"));
        let err = bad
            .list(&ctx, p("vault.rar"), None)
            .await
            .expect_err("wrong password must fail");
        assert_eq!(err.kind(), VfsErrorKind::PermissionDenied);

        // Right password decrypts header + payload.
        let good = UnpackNode::from_registry(
            mem,
            &reg,
            ArchivePool::with_default_budgets(),
            0x5555,
        )
        .with_password(Some("secret-pass"));
        assert_eq!(
            read_all(&good, &ctx, "vault.rar/vault/secret.txt").await,
            secret
        );
    });
}

#[test]
fn rar29_legacy_shift_jis_0x5c_trail_byte_decoded_without_splitting() {
    futures_lite::future::block_on(async {
        // Shift-JIS bytes for "表現/能力.txt":
        // '表' = 0x95 0x5C (trail byte 0x5C == ASCII '\'!), '現' = 0x8C 0xBB,
        // '/'  = 0x2F,
        // '能' = 0x94 0x5C (trail byte 0x5C!), '力' = 0x97 0xCD, ".txt"
        let sjis_name: Vec<u8> = vec![
            0x95, 0x5C, 0x8C, 0xBB, b'/', 0x94, 0x5C, 0x97, 0xCD, b'.', b't', b'x', b't',
        ];
        let payload = b"Shift-JIS legacy RAR29 payload with 0x5C Kanji!".repeat(10);

        let mut b = Builder::new(ArchiveVersion::Rar29).store(false);
        b.add_bytes(sjis_name, payload.clone(), None, None).unwrap();
        let archive = b.to_bytes().unwrap();

        let mem = Arc::new(MemFs::new(0x40));
        mem.state().insert_file(p("legacy.rar"), archive).unwrap();
        let reg = ArchiveRegistry::new().with_format(RarFormat::new());
        let unpack = UnpackNode::from_registry(
            mem,
            &reg,
            ArchivePool::with_default_budgets(),
            0x6666,
        )
        .with_encoding(CharsetPolicy::parse("shift-jis").unwrap());
        let ctx = IoCtx::default();

        let root_children = unpack.list(&ctx, p("legacy.rar"), None).await.unwrap();
        assert_eq!(root_children.len(), 1);
        assert_eq!(root_children[0].canonical_name.as_ref(), "表現");
        assert!(root_children[0].is_dir());

        let got = read_all(&unpack, &ctx, "legacy.rar/表現/能力.txt").await;
        assert_eq!(got, payload);
    });
}

#[test]
fn toml_graph_compiles_fused_unpack_with_rar_driver() {
    let mut reg = GraphRegistry::new();
    anymount_source_memfs::register(&mut reg);
    let mut archives = ArchiveRegistry::new();
    anymount_op_rar::register_format(&mut archives);
    anymount_archive::register(&mut reg, archives);

    let graph = LogicalGraph::from_toml_str(
        r#"
        [nodes.mem]
        type = "memfs"

        [nodes.rar]
        type = "unpack"
        input = "mem"
        formats = ["rar"]
        encoding = "auto"
        toc_budget = "16MiB"
        decode_budget = "32MiB"
        "#,
        &reg,
    )
    .expect("parse & validate TOML");
    let state = StatefulRegistry::new();
    let node = graph
        .compile_node("rar", SinkExecModel::AsyncEventLoop, &reg, &state)
        .expect("compile unpack node");
    assert_eq!(
        node.capabilities().mutability,
        anymount_core::Mutability::ReadOnly
    );
}

#[test]
fn large_rar5_streaming_reuses_live_cursor_across_sequential_skip_and_backward_seek() {
    futures_lite::future::block_on(async {
        // Multi-file solid RAR5 with `decode_budget = 0`: proves ONE single live stream traverses
        // prefix -> 192 KiB multi-chunk file -> tail file with `stream_open_count == 1`.
        let prefix = b"prefix entry before big rar file".to_vec();
        let payload: Vec<u8> = (0..192 * 1024).map(|i| ((i * 73 + 29) & 0xFF) as u8).collect();
        let tail = b"tail entry right after big rar file!".to_vec();
        let mut b = Builder::new(ArchiveVersion::Rar50).solid(true);
        b.add_bytes(b"prefix.txt".to_vec(), prefix.clone(), None, None)
            .unwrap();
        b.add_bytes(b"stream.bin".to_vec(), payload.clone(), None, None)
            .unwrap();
        b.add_bytes(b"tail.txt".to_vec(), tail.clone(), None, None)
            .unwrap();
        let raw_rar = b.to_bytes().unwrap();

        let mem = Arc::new(MemFs::new(0x95));
        mem.state().insert_file(p("big.rar"), raw_rar).unwrap();
        let pool = ArchivePool::new(4 * 1024 * 1024, 0);
        let reg = ArchiveRegistry::new().with_format(RarFormat::new());
        let unpack = UnpackNode::from_registry(mem, &reg, Arc::clone(&pool), 0x96);
        let ctx = IoCtx::default();

        assert_eq!(read_all(&unpack, &ctx, "big.rar/prefix.txt").await, prefix);
        assert_eq!(pool.stream_open_count(), 1);

        let (meta, plan) = unpack.open_read(&ctx, p("big.rar/stream.bin")).await.unwrap();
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

        assert_eq!(read_all(&unpack, &ctx, "big.rar/tail.txt").await, tail);
        assert_eq!(pool.stream_open_count(), 1);
        assert_eq!(pool.decoded_entry_count(), 0);

        let mid = BlobExecutor::read_owned(&plan, &ctx, 50_000, 1024).await.unwrap();
        assert_eq!(mid, &payload[50_000..51_024]);
        assert_eq!(pool.stream_open_count(), 2);
        let jumped = BlobExecutor::read_owned(&plan, &ctx, 140_000, 2048).await.unwrap();
        assert_eq!(jumped, &payload[140_000..142_048]);
        assert_eq!(pool.stream_open_count(), 2);
        let rewound = BlobExecutor::read_owned(&plan, &ctx, 77, 512).await.unwrap();
        assert_eq!(rewound, &payload[77..589]);
        assert_eq!(pool.stream_open_count(), 3);
    });
}

#[test]
fn rar5_two_phase_password_pool_and_per_path_encoding_rules() {
    futures_lite::future::block_on(async {
        let hp_secret = b"RAR5 header-encrypted secret from pool!".repeat(10);
        let data_secret = b"RAR5 data-only encrypted secret from pool!".repeat(10);
        let sjis_payload = b"RAR29 CP932 via per-path encoding rule!".to_vec();

        let mut b_hp = Builder::new(ArchiveVersion::Rar50)
            .password(Some(b"pool-hp-pw".to_vec()))
            .header_encryption(true);
        b_hp.add_bytes(b"hp.txt".to_vec(), hp_secret.clone(), None, None)
            .unwrap();
        let hp_rar = b_hp.to_bytes().unwrap();

        let mut b_data = Builder::new(ArchiveVersion::Rar50)
            .password(Some(b"pool-data-pw".to_vec()))
            .header_encryption(false);
        b_data
            .add_bytes(b"data.txt".to_vec(), data_secret.clone(), None, None)
            .unwrap();
        let data_rar = b_data.to_bytes().unwrap();

        let mut b_locked = Builder::new(ArchiveVersion::Rar50)
            .password(Some(b"missing-pw".to_vec()))
            .header_encryption(true);
        b_locked
            .add_bytes(b"x.txt".to_vec(), b"nope".to_vec(), None, None)
            .unwrap();
        let locked_rar = b_locked.to_bytes().unwrap();

        let sjis_name: Vec<u8> = vec![0x95, 0x5C, 0x8C, 0xBB, b'.', b't', b'x', b't']; // "表現.txt"
        let mut b_sjis = Builder::new(ArchiveVersion::Rar29).store(false);
        b_sjis
            .add_bytes(sjis_name, sjis_payload.clone(), None, None)
            .unwrap();
        let sjis_rar = b_sjis.to_bytes().unwrap();

        let mut reg = GraphRegistry::new();
        anymount_source_memfs::register(&mut reg);
        let mut archives = ArchiveRegistry::new();
        anymount_op_rar::register_format(&mut archives);
        anymount_archive::register(&mut reg, archives);

        let toml = r#"
[nodes.mem]
type = "memfs"

[nodes.rar]
type = "unpack"
input = "mem"
formats = ["rar"]
encoding = "utf-8"
passwords = ["wrong-1", "pool-hp-pw", "pool-data-pw"]

[[nodes.rar.rules]]
match = "/jp/**"
encoding = "cp932"
"#;
        let graph = LogicalGraph::from_toml_str(toml, &reg).expect("parse RAR TOML");
        let state = StatefulRegistry::new();
        let node = graph
            .compile_node("rar", SinkExecModel::SyncThreadPool, &reg, &state)
            .expect("compile RAR unpack");

        let mem_state: Arc<anymount_source_memfs::MemFsState> =
            state.get_or_init_arc("mem", || unreachable!());
        mem_state.insert_file(p("hp.rar"), hp_rar).unwrap();
        mem_state.insert_file(p("data.rar"), data_rar).unwrap();
        mem_state.insert_file(p("locked.rar"), locked_rar).unwrap();
        mem_state.insert_file(p("jp/sjis.rar"), sjis_rar).unwrap();

        let ctx = IoCtx::default();

        // 1. Header-encrypted RAR5 unlocked via pool
        assert_eq!(read_all(node.as_ref(), &ctx, "hp.rar/hp.txt").await, hp_secret);

        // 2. Data-only encrypted RAR5 unlocked lazily on first read via pool
        let listed = node.list(&ctx, p("data.rar"), None).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            read_all(node.as_ref(), &ctx, "data.rar/data.txt").await,
            data_secret
        );

        // 3. Per-path encoding rule decodes Shift-JIS `表現.txt` under `/jp/**`
        assert_eq!(
            read_all(node.as_ref(), &ctx, "jp/sjis.rar/表現.txt").await,
            sjis_payload
        );

        // 4. Exhausted pool returns PermissionDenied
        let err = node.list(&ctx, p("locked.rar"), None).await.unwrap_err();
        assert_eq!(err.kind(), VfsErrorKind::PermissionDenied);
    });
}
